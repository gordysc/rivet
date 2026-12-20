//! Slash commands, interactive blocks, interactions, response URLs, single-use triggers, modals,
//! ephemeral messages, `/me` action messages, and block lifecycle under edits, forwards, deletion,
//! retention, and legal holds.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aws_lc_rs::hmac;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rivet_core::account::Secret;
use rivet_core::admin::ListAuditLog;
use rivet_core::apps::{
    APP_EVENT_ID_HEADER, APP_EVENT_SCHEMA_VERSION, APP_EVENT_SIGNATURE_HEADER, APP_EVENT_TIMESTAMP_HEADER, BotScope, Create as CreateApp,
    CreateToken, RotateEventsSecret,
};
use rivet_core::blocks::{
    ActionElement, ActionValue, Block, BlockImage, ButtonElement, ButtonStyle, CheckboxesElement, DatePickerElement, InputElement,
    MAX_BLOCKS_PER_MESSAGE, OverflowElement, OverflowOption, PlainTextInputElement, RadioButtonsElement, SectionAccessory, SelectOption,
    StaticSelectElement, TextObject, TimePickerElement,
};
use rivet_core::channel::{Archive, Create as CreateChannel, Invite as InviteToChannel, Join};
use rivet_core::commands::{
    Act, ActModal, AppCommandRequest, AppInteractionRequest, CloseModal, CommandResponse, CommandSource, CreateCommand, DeleteCommand,
    GetInteractions, GetModal, InteractionResponse, List as ListCommands, ListAppCommands, MAX_COMMANDS_PER_APP, ModalViewInput, OpenModal,
    ResponseType, ResponseUrlPayload, Run as RunCommand, SetInteractions, SubmitModal, SubmitModalOutput, UpdateCommand, UpdateModal,
    ViewSubmissionResponse,
};
use rivet_core::compliance::{CreateHold, HoldTarget, ListHoldItems, RetentionPolicy, SetChannelRetention};
use rivet_core::event::{ServerFrame, Signal};
use rivet_core::message::{
    Anchor, Delete as DeleteMessage, Edit as EditMessage, Forward, History, MessageKind, Post, PostEphemeral, PostKind,
};
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::search::Messages as SearchMessages;
use rivet_core::workspace::Role;
use rivet_core::{BotAppId, ErrorCode, MemberId};
use rivet_server::App;
use rivet_server::app::{AppOptions, Clock};
use rivet_server::apps::AppEventsOptions;
use rivet_server::bus::Bus;
use rivet_server::compliance::enforce_retention_once;
use rivet_server::totp::SecretKey;
use sqlx::PgPool;
use subtle::ConstantTimeEq as _;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::harness::{PATIENCE, Person, SECRET_KEY, serve_with, server_pool};

/// Minimal valid 1x1 PNG image bytes used to test safe external block image fetching and workspace files.
const TINY_PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00,
    0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, b'I', b'D', b'A', b'T', 0x08, 0xd7, 0x63,
    0xf8, 0xcf, 0xc0, 0x00, 0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xdd, 0x8d, 0xb0, 0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xae,
    0x42, 0x60, 0x82,
];

/// Reads an image through the same authenticated route as a workspace client.
async fn download(person: &Person, path: &str) -> StatusCode {
    person
        .http
        .get(format!("http://{}{path}", person.address))
        .bearer_auth(person.token.as_ref().unwrap().expose())
        .header(WORKSPACE_HEADER, person.workspace.as_ref().unwrap().workspace.id.to_string())
        .send()
        .await
        .unwrap()
        .status()
}

/// One HTTP request recorded by [`LocalReceiver`].
#[derive(Clone, Debug)]
struct CapturedCallback {
    /// Request path (`/command` or `/interact`).
    path: String,
    /// `X-Rivet-Timestamp` header.
    timestamp: Option<String>,
    /// `X-Rivet-Signature` header.
    signature: Option<String>,
    /// `X-Rivet-Event-Id` header.
    event_id: Option<String>,
    /// Raw JSON body bytes exactly as sent over the wire.
    raw_body: Vec<u8>,
}

/// Scripted HTTP response for one callback arriving at [`LocalReceiver`].
enum ScriptedReply {
    /// Immediate status and JSON body.
    Json(StatusCode, String),
    /// Immediate status and plain-text body.
    Plain(StatusCode, String),
    /// Wait until `release` is notified before answering (used to test the ~3s deadline cleanly).
    Hold(Arc<Notify>),
    /// Signals arrival and waits for permission to return a JSON answer.
    Paused(Arc<Notify>, Arc<Notify>, String),
}

/// Shared state behind [`LocalReceiver`].
#[derive(Clone, Default)]
struct ReceiverState {
    /// Captured requests in arrival order.
    captured: Arc<Mutex<Vec<CapturedCallback>>>,
    /// FIFO queue of scripted responses for `/command` and `/interact`.
    replies: Arc<Mutex<VecDeque<ScriptedReply>>>,
}

/// Small local HTTP receiver serving slash commands, interactions, and a test PNG image.
struct LocalReceiver {
    /// Bound `127.0.0.1:<port>` address.
    addr: SocketAddr,
    /// Shared captured requests and reply scripts.
    state: ReceiverState,
    /// Background Axum task aborted on drop.
    task: tokio::task::JoinHandle<()>,
}

impl LocalReceiver {
    /// Starts a new local receiver on an ephemeral loopback port.
    async fn start() -> Self {
        let state = ReceiverState::default();
        let router = Router::new()
            .route("/command", post(handle_command))
            .route("/interact", post(handle_interact))
            .route("/image.png", get(serve_png))
            .route("/not-image", get(|| async { ([(CONTENT_TYPE, "text/plain")], "hello") }))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self { addr, state, task }
    }

    /// Formats a local HTTP URL for `path`.
    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// Enqueues a JSON reply for the next callback.
    fn push_json(&self, status: StatusCode, value: &impl serde::Serialize) {
        self.state.replies.lock().unwrap().push_back(ScriptedReply::Json(status, serde_json::to_string(value).unwrap()));
    }

    /// Enqueues a raw text reply for the next callback.
    fn push_plain(&self, status: StatusCode, body: impl Into<String>) {
        self.state.replies.lock().unwrap().push_back(ScriptedReply::Plain(status, body.into()));
    }

    /// Enqueues a stalled reply that waits on `release` so timeout tests finish deterministically.
    fn push_hold(&self, release: Arc<Notify>) {
        self.state.replies.lock().unwrap().push_back(ScriptedReply::Hold(release));
    }

    /// Stops the next callback between receipt and reply so the test can change workspace state.
    fn pause(&self, answer: &impl serde::Serialize) -> (Arc<Notify>, Arc<Notify>) {
        let arrived = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        self.state.replies.lock().unwrap().push_back(ScriptedReply::Paused(
            arrived.clone(),
            release.clone(),
            serde_json::to_string(answer).unwrap(),
        ));
        (arrived, release)
    }

    /// Returns a snapshot of every captured callback.
    fn captured(&self) -> Vec<CapturedCallback> {
        self.state.captured.lock().unwrap().clone()
    }
}

impl Drop for LocalReceiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Handles `POST /command` on [`LocalReceiver`].
async fn handle_command(State(state): State<ReceiverState>, headers: HeaderMap, body: Bytes) -> Response {
    record_and_reply("/command", &state, headers, body).await
}

/// Handles `POST /interact` on [`LocalReceiver`].
async fn handle_interact(State(state): State<ReceiverState>, headers: HeaderMap, body: Bytes) -> Response {
    record_and_reply("/interact", &state, headers, body).await
}

/// Serves [`TINY_PNG`] for safe block image fetch tests.
async fn serve_png() -> Response {
    ([(CONTENT_TYPE, "image/png")], TINY_PNG).into_response()
}

/// Captures callback headers/body and pops the next scripted reply (defaulting to empty 200 OK).
async fn record_and_reply(path: &str, state: &ReceiverState, headers: HeaderMap, body: Bytes) -> Response {
    state.captured.lock().unwrap().push(CapturedCallback {
        path: path.to_owned(),
        timestamp: headers.get(APP_EVENT_TIMESTAMP_HEADER).and_then(|v| v.to_str().ok()).map(str::to_owned),
        signature: headers.get(APP_EVENT_SIGNATURE_HEADER).and_then(|v| v.to_str().ok()).map(str::to_owned),
        event_id: headers.get(APP_EVENT_ID_HEADER).and_then(|v| v.to_str().ok()).map(str::to_owned),
        raw_body: body.to_vec(),
    });
    let next = state.replies.lock().unwrap().pop_front();
    match next {
        Some(ScriptedReply::Json(status, body)) => (status, [(CONTENT_TYPE, "application/json")], body).into_response(),
        Some(ScriptedReply::Plain(status, body)) => (status, [(CONTENT_TYPE, "text/plain")], body).into_response(),
        Some(ScriptedReply::Paused(arrived, release, body)) => {
            arrived.notify_one();
            release.notified().await;
            ([(CONTENT_TYPE, "application/json")], body).into_response()
        }
        Some(ScriptedReply::Hold(release)) => {
            release.notified().await;
            StatusCode::OK.into_response()
        }
        None => StatusCode::OK.into_response(),
    }
}

/// Verifies at least one `v1=<hex>` entry in `header` matches HMAC-SHA256(`secret`, `v1:{ts}:{body}`).
fn verify_hmac(secret: &Secret, timestamp: &str, body: &[u8], header: &str) -> bool {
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
    header
        .split(',')
        .map(str::trim)
        .filter_map(|part| part.strip_prefix("v1="))
        .any(|candidate| candidate.len() == expected.len() && bool::from(candidate.as_bytes().ct_eq(expected.as_bytes())))
}

/// Starts a test server wired to `receiver`'s loopback address and returns `(address, clock)`.
async fn start_server(db: PgPool, receiver: &LocalReceiver, mut app_events: AppEventsOptions) -> (String, Clock) {
    let clock = Clock::default();
    app_events.allowed_loopback_targets.push(receiver.addr);
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        secret_key: Some(SecretKey::from_secret(&Secret::new(SECRET_KEY)).unwrap()),
        clock: clock.clone(),
        app_events,
        ..AppOptions::default()
    };
    let address = serve_with(db, Bus::local(), options).await;
    (address, clock)
}

/// Starts a server using [`server_pool`] and also returns the [`App`] handle for deterministic
/// retention checks (`enforce_retention_once`).
async fn start_server_with_app(db: PgPool, receiver: &LocalReceiver) -> (String, Clock, App) {
    let clock = Clock::default();
    let mut app_events = AppEventsOptions::default();
    app_events.allowed_loopback_targets.push(receiver.addr);
    let options = AppOptions {
        limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()),
        secret_key: Some(SecretKey::from_secret(&Secret::new(SECRET_KEY)).unwrap()),
        clock: clock.clone(),
        app_events,
        ..AppOptions::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let pool = server_pool(&db);
    let shutdown_db = pool.clone();
    let app = App::with_options(pool, Bus::local(), options);
    let router = app.clone().router();
    let drain = Arc::clone(&app.drain);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                while !shutdown_db.is_closed() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                drain.begin_stop();
            })
            .await;
    });
    (address, clock, app)
}

/// Creates a bot [`Person`] wrapper with a bearer token for calling bot-scoped methods directly.
async fn create_bot_person(owner: &Person, scopes: Vec<BotScope>, name: &str) -> (BotAppId, MemberId, Person) {
    let app = owner.call(CreateApp { name: name.into(), description: "Test app".into(), scopes }).await.unwrap();
    let tok = owner.call(CreateToken { app: app.id, name: "test".into() }).await.unwrap();
    let mut bot = Person::stranger(&owner.address);
    bot.token = Some(tok.token);
    bot.workspace = owner.workspace.clone();
    (app.id, app.bot_member, bot)
}

/// Waits for the next gateway signal matching `predicate`.
async fn wait_signal<T>(gw: &mut crate::harness::Gateway, mut predicate: impl FnMut(Signal) -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for expected gateway signal");
        let frame = tokio::time::timeout(remaining, gw.next()).await.expect("timed out waiting for gateway frame");
        if let ServerFrame::Signal { signal } = frame
            && let Some(matched) = predicate(signal)
        {
            return matched;
        }
    }
}

/// Registration, uniqueness, built-in collision refusal, per-app limit, guest/scope checks,
/// composer autocompletion listing, and audit entries without URLs or secrets.
#[sqlx::test]
async fn register_update_delete_and_list_commands(db: PgPool) {
    let receiver = LocalReceiver::start().await;
    let (addr, _) = start_server(db, &receiver, AppEventsOptions::default()).await;
    let owner = Person::founder(&addr, "Ada").await;
    let member = owner.invite("Bob", Role::Member).await;
    let guest = owner.invite("Gus", Role::Guest).await;

    // App without `commands` scope cannot register a command.
    let no_scope =
        owner.call(CreateApp { name: "NoScope".into(), description: String::new(), scopes: vec![BotScope::MessagesWrite] }).await.unwrap();
    assert_eq!(
        owner
            .refused(CreateCommand {
                app: no_scope.id,
                name: "deploy".into(),
                description: "Deploy".into(),
                usage_hint: String::new(),
                url: receiver.url("/command"),
            })
            .await,
        ErrorCode::Forbidden
    );

    let (app_id, _, bot) = create_bot_person(&owner, vec![BotScope::Commands], "Deployer").await;
    let (app2_id, _, _) = create_bot_person(&owner, vec![BotScope::Commands], "OtherApp").await;

    // Built-in command names are rejected.
    assert_eq!(
        owner
            .refused(CreateCommand {
                app: app_id,
                name: "me".into(),
                description: "Shadow built-in".into(),
                usage_hint: String::new(),
                url: receiver.url("/command"),
            })
            .await,
        ErrorCode::Invalid
    );
    assert_eq!(
        owner
            .refused(CreateCommand {
                app: app_id,
                name: "/topic".into(),
                description: "Shadow topic".into(),
                usage_hint: String::new(),
                url: receiver.url("/command"),
            })
            .await,
        ErrorCode::Invalid
    );

    // Guests and bots cannot register commands.
    assert_eq!(
        guest
            .refused(CreateCommand {
                app: app_id,
                name: "deploy".into(),
                description: "Deploy".into(),
                usage_hint: String::new(),
                url: receiver.url("/command"),
            })
            .await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        bot.refused(CreateCommand {
            app: app_id,
            name: "deploy".into(),
            description: "Deploy".into(),
            usage_hint: String::new(),
            url: receiver.url("/command"),
        })
        .await,
        ErrorCode::Forbidden
    );

    // Register a command; returns the initial signing secret once.
    let created = owner
        .call(CreateCommand {
            app: app_id,
            name: "/Deploy".into(),
            description: "Deploy a release".into(),
            usage_hint: "[env]".into(),
            url: receiver.url("/command"),
        })
        .await
        .unwrap();
    assert_eq!(created.command.name, "deploy");
    assert!(created.signing_secret.is_some());

    // Duplicate name in the same workspace (even on another app) is refused.
    assert_eq!(
        owner
            .refused(CreateCommand {
                app: app2_id,
                name: "deploy".into(),
                description: "Duplicate".into(),
                usage_hint: String::new(),
                url: receiver.url("/command"),
            })
            .await,
        ErrorCode::Conflict
    );

    // `commands.list` returns built-ins plus the active app command, without exposing URLs.
    let listed = member.call(ListCommands {}).await.unwrap();
    assert!(listed.commands.iter().any(|c| c.name == "me" && c.source == CommandSource::BuiltIn));
    assert!(listed.commands.iter().any(|c| {
        c.name == "deploy"
            && c.description == "Deploy a release"
            && c.usage_hint == "[env]"
            && matches!(&c.source, CommandSource::App { app_id: id, app_name } if *id == app_id && app_name == "Deployer")
    }));

    // App manager can update, list, and delete commands.
    let updated = owner
        .call(UpdateCommand {
            command: created.command.id,
            name: None,
            description: Some("Ship a release".into()),
            usage_hint: Some("[env] [tag]".into()),
            url: None,
        })
        .await
        .unwrap();
    assert_eq!(updated.description, "Ship a release");
    assert_eq!(owner.call(ListAppCommands { app: app_id }).await.unwrap().commands.len(), 1);

    // Per-app limit (`MAX_COMMANDS_PER_APP`) is enforced.
    for i in 1..MAX_COMMANDS_PER_APP {
        owner
            .call(CreateCommand {
                app: app_id,
                name: format!("cmd_{i}"),
                description: format!("Command {i}"),
                usage_hint: String::new(),
                url: receiver.url("/command"),
            })
            .await
            .unwrap();
    }
    assert_eq!(
        owner
            .refused(CreateCommand {
                app: app_id,
                name: "one_too_many".into(),
                description: "Too many".into(),
                usage_hint: String::new(),
                url: receiver.url("/command"),
            })
            .await,
        ErrorCode::Invalid
    );

    // Deleting removes the command from autocompletion.
    owner.call(DeleteCommand { command: created.command.id }).await.unwrap();
    let after_del = member.call(ListCommands {}).await.unwrap();
    assert!(!after_del.commands.iter().any(|c| c.name == "deploy"));

    // Audit log records setup actions without ever storing URLs or secrets.
    let audit = owner.call(ListAuditLog { after: None, limit: Some(100) }).await.unwrap();
    let raw_audit = serde_json::to_string(&audit).unwrap();
    assert!(audit.entries.iter().any(|e| e.action == "app.command_created"));
    assert!(audit.entries.iter().any(|e| e.action == "app.command_updated"));
    assert!(audit.entries.iter().any(|e| e.action == "app.command_deleted"));
    assert!(!raw_audit.contains(&receiver.url("/command")), "audit log must never include callback URLs");
    assert!(!raw_audit.contains(created.signing_secret.unwrap().expose()), "audit log must never include signing secrets");
}

/// Running slash commands in a public channel, a thread, and a private channel, permission checks
/// (not joined, archived, guest, other workspace), signatures with rotation, and slow/broken apps.
#[sqlx::test]
async fn run_commands_permissions_signatures_and_failures(db: PgPool) {
    let receiver = LocalReceiver::start().await;
    let opts = AppEventsOptions { command_timeout: Duration::from_millis(250), ..AppEventsOptions::default() };
    let (addr, _) = start_server(db, &receiver, opts).await;

    let owner = Person::founder(&addr, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;
    let guest = owner.invite("Gus", Role::Guest).await;
    let outsider = Person::founder(&addr, "Eve").await;

    let general = owner.channel("general").await;
    let unjoined_pub =
        owner.call(CreateChannel { name: "releases".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let private_ch = owner.call(CreateChannel { name: "secret".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let archived_ch = owner.call(CreateChannel { name: "old".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    owner.call(Archive { channel: archived_ch }).await.unwrap();
    owner.call(InviteToChannel { channel: private_ch, members: vec![guest.member()] }).await.unwrap();

    let (app_id, _, _) = create_bot_person(&owner, vec![BotScope::Commands], "ShipBot").await;
    let secret1 = owner
        .call(CreateCommand {
            app: app_id,
            name: "ship".into(),
            description: "Ship code".into(),
            usage_hint: "[target]".into(),
            url: receiver.url("/command"),
        })
        .await
        .unwrap()
        .signing_secret
        .unwrap();

    // 1. Run in public channel -> `in_channel` message with verified signature.
    receiver.push_json(
        StatusCode::OK,
        &CommandResponse { response_type: ResponseType::InChannel, text: "Deploying staging!".into(), blocks: vec![] },
    );
    let run_pub = owner.call(RunCommand { channel: general, thread: None, command: "ship".into(), text: "staging".into() }).await.unwrap();
    assert_eq!(run_pub.message.as_ref().unwrap().text, "Deploying staging!");
    let cap = receiver.captured().pop().unwrap();
    assert_eq!(cap.path, "/command");
    assert!(cap.event_id.is_some());
    assert!(verify_hmac(&secret1, cap.timestamp.as_deref().unwrap(), &cap.raw_body, cap.signature.as_deref().unwrap()));
    let parsed: AppCommandRequest = serde_json::from_slice(&cap.raw_body).unwrap();
    assert_eq!(parsed.schema_version, APP_EVENT_SCHEMA_VERSION);
    assert_eq!(parsed.kind, "slash_command");
    assert_eq!(parsed.command, "ship");
    assert_eq!(parsed.text, "staging");

    // 2. Run in a thread -> reply lands inside the thread.
    let root = owner.post(general, "Release thread").await;
    receiver.push_json(
        StatusCode::OK,
        &CommandResponse { response_type: ResponseType::InChannel, text: "Thread deploy ok".into(), blocks: vec![] },
    );
    let run_thread =
        owner.call(RunCommand { channel: general, thread: Some(root.id), command: "/ship".into(), text: "canary".into() }).await.unwrap();
    assert_eq!(run_thread.message.as_ref().unwrap().thread, Some(root.id));

    // 3. Rotate signing secret: both old and new secrets co-sign during grace window.
    let rotated = owner.call(RotateEventsSecret { app: app_id }).await.unwrap();
    receiver.push_json(
        StatusCode::OK,
        &CommandResponse { response_type: ResponseType::InChannel, text: "Private deploy ok".into(), blocks: vec![] },
    );
    let run_priv =
        guest.call(RunCommand { channel: private_ch, thread: None, command: "ship".into(), text: "private".into() }).await.unwrap();
    assert_eq!(run_priv.message.as_ref().unwrap().channel, private_ch);
    let cap_rot = receiver.captured().pop().unwrap();
    let ts = cap_rot.timestamp.as_deref().unwrap();
    let sig = cap_rot.signature.as_deref().unwrap();
    assert!(verify_hmac(&secret1, ts, &cap_rot.raw_body, sig));
    assert!(verify_hmac(&rotated.secret, ts, &cap_rot.raw_body, sig));

    // 4. Permissions refused: not joined, archived channel, guest on unjoined public channel, other workspace.
    assert_eq!(
        bob.refused(RunCommand { channel: unjoined_pub, thread: None, command: "ship".into(), text: "x".into() }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        owner.refused(RunCommand { channel: archived_ch, thread: None, command: "ship".into(), text: "x".into() }).await,
        ErrorCode::Forbidden
    );
    assert_eq!(
        guest.refused(RunCommand { channel: unjoined_pub, thread: None, command: "ship".into(), text: "x".into() }).await,
        ErrorCode::NotFound
    );
    let outsider_ch = outsider.channel("general").await;
    assert_eq!(
        outsider.refused(RunCommand { channel: outsider_ch, thread: None, command: "ship".into(), text: "x".into() }).await,
        ErrorCode::NotFound
    );

    // 5. Slow app times out within `command_timeout` and gives a clear sentence without leaking command text or URL.
    let release = Arc::new(Notify::new());
    receiver.push_hold(Arc::clone(&release));
    let secret_arg = "super_secret_command_arg_123";
    let err = owner.call(RunCommand { channel: general, thread: None, command: "ship".into(), text: secret_arg.into() }).await.unwrap_err();
    release.notify_one();
    assert!(err.message.contains("did not answer"), "got: {}", err.message);
    assert!(!err.message.contains(secret_arg));
    assert!(!err.message.contains(&receiver.url("/command")));

    // 6. Broken app (HTTP 500) and invalid JSON both return safe sentences.
    receiver.push_plain(StatusCode::INTERNAL_SERVER_ERROR, "stack trace secret");
    let err500 =
        owner.call(RunCommand { channel: general, thread: None, command: "ship".into(), text: secret_arg.into() }).await.unwrap_err();
    assert!(!err500.message.contains("stack trace"));
    assert!(!err500.message.contains(secret_arg));

    receiver.push_plain(StatusCode::OK, "not valid json");
    let err_json =
        owner.call(RunCommand { channel: general, thread: None, command: "ship".into(), text: secret_arg.into() }).await.unwrap_err();
    assert!(err_json.message.contains("unreadable"), "got: {}", err_json.message);
}

/// Delayed answers through `response_url`, max-uses enforcement, and expiry via `Clock::advance`.
#[sqlx::test]
async fn delayed_response_url_and_limits(db: PgPool) {
    let receiver = LocalReceiver::start().await;
    let opts = AppEventsOptions { response_url_max_uses: 2, response_url_ttl: Duration::from_secs(60), ..AppEventsOptions::default() };
    let (addr, clock) = start_server(db, &receiver, opts).await;

    let owner = Person::founder(&addr, "Ada").await;
    let general = owner.channel("general").await;
    let (app_id, _, _) = create_bot_person(&owner, vec![BotScope::Commands], "LateBot").await;
    owner
        .call(CreateCommand {
            app: app_id,
            name: "build".into(),
            description: "Run a build".into(),
            usage_hint: String::new(),
            url: receiver.url("/command"),
        })
        .await
        .unwrap();

    // Empty 200 OK acknowledges synchronously.
    let run = owner.call(RunCommand { channel: general, thread: None, command: "build".into(), text: String::new() }).await.unwrap();
    assert!(run.message.is_none());
    assert!(run.ephemeral.is_none());

    let req: AppCommandRequest = serde_json::from_slice(&receiver.captured().pop().unwrap().raw_body).unwrap();
    let full_url = format!("http://{addr}{}", req.response_url);
    let http = reqwest::Client::new();

    // Losing the command scope invalidates a pending response without consuming a use.
    let set_scope = |scope| rivet_core::apps::Update { app: app_id, name: None, description: None, scopes: Some(vec![scope]) };
    owner.call(set_scope(BotScope::MessagesWrite)).await.unwrap();
    let denied = http
        .post(&full_url)
        .json(&ResponseUrlPayload {
            response_type: ResponseType::InChannel,
            text: Uuid::new_v4().to_string(),
            blocks: vec![],
            replace_original: false,
            delete_original: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    owner.call(set_scope(BotScope::Commands)).await.unwrap();

    // Use 1: post an in_channel update.
    let r1 = http
        .post(&full_url)
        .json(&ResponseUrlPayload {
            response_type: ResponseType::InChannel,
            text: "Build step 1 complete".into(),
            blocks: vec![],
            replace_original: false,
            delete_original: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);

    // Use 2: post an ephemeral follow-up.
    let r2 = http
        .post(&full_url)
        .json(&ResponseUrlPayload {
            response_type: ResponseType::Ephemeral,
            text: "Build logs ready".into(),
            blocks: vec![],
            replace_original: false,
            delete_original: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);

    // Use 3 exceeds `response_url_max_uses == 2` and returns 410 Gone.
    let r3 = http
        .post(&full_url)
        .json(&ResponseUrlPayload {
            response_type: ResponseType::InChannel,
            text: "Too many".into(),
            blocks: vec![],
            replace_original: false,
            delete_original: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::GONE);

    // A fresh command's response URL expires once the clock passes `response_url_ttl`.
    owner.call(RunCommand { channel: general, thread: None, command: "build".into(), text: String::new() }).await.unwrap();
    let req2: AppCommandRequest = serde_json::from_slice(&receiver.captured().pop().unwrap().raw_body).unwrap();
    clock.advance(Duration::from_secs(61));
    let expired = http
        .post(format!("http://{addr}{}", req2.response_url))
        .json(&ResponseUrlPayload {
            response_type: ResponseType::InChannel,
            text: "Too late".into(),
            blocks: vec![],
            replace_original: false,
            delete_original: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), StatusCode::GONE);
}

/// Validates every invalid block category at the edge, plus safe external image proxying and
/// workspace `file_id` embedding.
#[sqlx::test]
async fn blocks_validation_and_safe_images(db: PgPool) {
    let receiver = LocalReceiver::start().await;
    let (addr, _) = start_server(db, &receiver, AppEventsOptions::default()).await;

    let owner = Person::founder(&addr, "Ada").await;
    let outsider = Person::founder(&addr, "Eve").await;
    let general = owner.channel("general").await;
    let private_ch = owner.call(CreateChannel { name: "priv".into(), purpose: String::new(), private: true }).await.unwrap().channel.id;
    let (app_id, bot_member, bot) = create_bot_person(
        &owner,
        vec![BotScope::MessagesWrite, BotScope::MessagesRead, BotScope::FilesWrite, BotScope::FilesRead],
        "CardBot",
    )
    .await;
    let _ = app_id;
    owner.call(InviteToChannel { channel: general, members: vec![bot_member] }).await.unwrap();
    owner.call(InviteToChannel { channel: private_ch, members: vec![bot_member] }).await.unwrap();

    // Humans cannot post blocks.
    assert_eq!(
        owner
            .refused(Post {
                channel: general,
                text: "hi".into(),
                thread: None,
                broadcast: false,
                nonce: Uuid::new_v4(),
                files: vec![],
                kind: PostKind::Text,
                blocks: vec![Block::Divider { block_id: None }],
            })
            .await,
        ErrorCode::Forbidden
    );

    // Invalid blocks are rejected with errors naming the offending block.
    let invalid_cases: Vec<Vec<Block>> = vec![
        vec![Block::Unknown],
        vec![Block::Section { block_id: None, text: None, fields: vec![], accessory: None }],
        vec![Block::Header { block_id: None, text: TextObject::mrkdwn("*bad*") }],
        vec![Block::Header { block_id: None, text: TextObject::plain("a".repeat(151)) }],
        (0..=MAX_BLOCKS_PER_MESSAGE).map(|_| Block::Divider { block_id: None }).collect(),
        vec![Block::Divider { block_id: Some("dup".into()) }, Block::Divider { block_id: Some("dup".into()) }],
        vec![Block::Actions { block_id: None, elements: vec![] }],
        vec![Block::Actions {
            block_id: None,
            elements: vec![ActionElement::Overflow(OverflowElement {
                action_id: "o".into(),
                options: vec![OverflowOption { text: TextObject::plain("Only one"), value: "1".into(), url: None }],
                confirm: None,
            })],
        }],
        vec![Block::Actions {
            block_id: None,
            elements: vec![ActionElement::DatePicker(DatePickerElement {
                action_id: "d".into(),
                placeholder: None,
                initial_date: Some("2026-02-30".into()),
                confirm: None,
            })],
        }],
        vec![Block::Actions {
            block_id: None,
            elements: vec![ActionElement::TimePicker(TimePickerElement {
                action_id: "t".into(),
                placeholder: None,
                initial_time: Some("25:00".into()),
                confirm: None,
            })],
        }],
        vec![Block::Actions {
            block_id: None,
            elements: vec![ActionElement::StaticSelect(StaticSelectElement {
                action_id: "s".into(),
                placeholder: None,
                options: vec![SelectOption { text: TextObject::plain("A"), value: "a".into(), description: None }],
                initial_option: Some("missing".into()),
                confirm: None,
            })],
        }],
        vec![Block::Actions {
            block_id: None,
            elements: vec![ActionElement::Checkboxes(CheckboxesElement {
                action_id: "c".into(),
                options: vec![SelectOption { text: TextObject::plain("A"), value: "a".into(), description: None }],
                initial_options: vec!["missing".into()],
                confirm: None,
            })],
        }],
        vec![Block::Actions {
            block_id: None,
            elements: vec![ActionElement::RadioButtons(RadioButtonsElement {
                action_id: "r".into(),
                options: vec![SelectOption { text: TextObject::plain("A"), value: "a".into(), description: None }],
                initial_option: Some("missing".into()),
                confirm: None,
            })],
        }],
        vec![Block::Input {
            block_id: None,
            label: TextObject::plain("Note"),
            element: InputElement::PlainTextInput(PlainTextInputElement {
                action_id: "in".into(),
                placeholder: None,
                initial_value: Some("line1\nline2".into()),
                multiline: false,
                min_length: None,
                max_length: None,
            }),
            hint: None,
            optional: false,
            dispatch_action: false,
        }],
        // SSRF private metadata IP refused.
        vec![Block::Image {
            block_id: None,
            image: BlockImage {
                image_url: Some("http://169.254.169.254/latest/meta-data".into()),
                file_id: None,
                image: None,
                alt_text: "ssrf".into(),
            },
            title: None,
        }],
        // Non-image content-type refused.
        vec![Block::Image {
            block_id: None,
            image: BlockImage { image_url: Some(receiver.url("/not-image")), file_id: None, image: None, alt_text: "bad".into() },
            title: None,
        }],
    ];
    for blocks in invalid_cases {
        assert_eq!(
            bot.refused(Post {
                channel: general,
                text: "fallback".into(),
                thread: None,
                broadcast: false,
                nonce: Uuid::new_v4(),
                files: vec![],
                kind: PostKind::Text,
                blocks,
            })
            .await,
            ErrorCode::Invalid
        );
    }

    // Valid external image is fetched server-side, `image_url` is cleared, and `/apps/images/{id}` is served with channel access control.
    let uploaded = bot.upload("chart.png", TINY_PNG.to_vec()).await;
    let posted = bot
        .call(Post {
            channel: private_ch,
            text: String::new(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Text,
            blocks: vec![
                Block::Header { block_id: None, text: TextObject::plain("Dashboard") },
                Block::Image {
                    block_id: None,
                    image: BlockImage {
                        image_url: Some(receiver.url("/image.png")),
                        file_id: None,
                        image: None,
                        alt_text: "Remote chart".into(),
                    },
                    title: None,
                },
                Block::Image {
                    block_id: None,
                    image: BlockImage { image_url: None, file_id: Some(uploaded.id), image: None, alt_text: "Uploaded chart".into() },
                    title: None,
                },
            ],
        })
        .await
        .unwrap();
    // Fallback text generated when `text` was blank.
    assert!(posted.text.contains("Dashboard"));
    let Block::Image { image: ref remote_img, .. } = posted.blocks[1] else { panic!("expected image block") };
    assert!(remote_img.image_url.is_none(), "raw external image_url must never reach clients");
    let internal_path = remote_img.image.as_deref().unwrap();
    assert!(internal_path.starts_with("/apps/images/"));

    // Channel member can download both the proxied image and the embedded workspace file.
    let img_resp = owner
        .http
        .get(format!("http://{addr}{internal_path}"))
        .bearer_auth(owner.token.as_ref().unwrap().expose())
        .header(WORKSPACE_HEADER, owner.workspace.as_ref().unwrap().workspace.id.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(img_resp.status(), StatusCode::OK);

    let file_resp = owner.get_file(uploaded.id, false, &[]).await;
    assert_eq!(file_resp.status(), StatusCode::OK);

    // Another workspace cannot download the proxied image.
    let denied = outsider
        .http
        .get(format!("http://{addr}{internal_path}"))
        .bearer_auth(outsider.token.as_ref().unwrap().expose())
        .header(WORKSPACE_HEADER, outsider.workspace.as_ref().unwrap().workspace.id.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::NOT_FOUND);

    let mut blocks = posted.blocks.clone();
    blocks[0] = Block::Divider { block_id: None };
    bot.call(EditMessage { message: posted.id, text: posted.text.clone(), blocks: Some(blocks.clone()) }).await.unwrap();
    let Block::Image { image, .. } = &mut blocks[2] else { panic!("expected file image") };
    image.image = Some(format!("/files/{}", rivet_core::FileId::new()));
    assert_eq!(bot.refused(EditMessage { message: posted.id, text: posted.text.clone(), blocks: Some(blocks) }).await, ErrorCode::Invalid);

    let reader = owner.invite("Bea", Role::Member).await;
    assert_eq!(download(&reader, internal_path).await, StatusCode::NOT_FOUND);
    assert_eq!(reader.get_file(uploaded.id, false, &[]).await.status(), StatusCode::NOT_FOUND);
    let forward =
        |message| Forward { message, channel: general, thread: None, broadcast: false, text: String::new(), nonce: Uuid::new_v4() };
    let first = owner.call(forward(posted.id)).await.unwrap();
    assert_eq!(download(&reader, internal_path).await, StatusCode::OK);
    assert_eq!(reader.get_file(uploaded.id, false, &[]).await.status(), StatusCode::OK);
    bot.call(EditMessage { message: posted.id, text: posted.text.clone(), blocks: Some(vec![]) }).await.unwrap();
    bot.call(DeleteMessage { message: posted.id }).await.unwrap();
    let second = reader.call(forward(first.id)).await.unwrap();
    owner.call(DeleteMessage { message: first.id }).await.unwrap();
    assert_eq!(download(&reader, internal_path).await, StatusCode::OK);
    assert_eq!(reader.get_file(uploaded.id, false, &[]).await.status(), StatusCode::OK);
    reader.call(DeleteMessage { message: second.id }).await.unwrap();
    assert_eq!(download(&reader, internal_path).await, StatusCode::NOT_FOUND);
    assert_eq!(reader.get_file(uploaded.id, false, &[]).await.status(), StatusCode::NOT_FOUND);

    // Deleting the attachment channel must leave the block in another channel readable.
    let source = owner.call(CreateChannel { name: "charts".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let file = owner.upload("chart.png", TINY_PNG.to_vec()).await;
    let mut post = Post {
        channel: source,
        text: String::new(),
        thread: None,
        broadcast: false,
        nonce: Uuid::new_v4(),
        files: vec![file.id],
        kind: PostKind::Text,
        blocks: vec![],
    };
    owner.call(post.clone()).await.unwrap();
    post.files.clear();
    post.channel = general;
    post.nonce = Uuid::new_v4();
    post.blocks = vec![Block::Image {
        block_id: None,
        title: None,
        image: BlockImage { image_url: None, file_id: Some(file.id), image: None, alt_text: file.name },
    }];
    let saved = bot.call(post).await.unwrap();
    owner.call(rivet_core::channel::Delete { channel: source }).await.unwrap();
    assert_eq!(reader.get_file(file.id, false, &[]).await.status(), StatusCode::OK);
    bot.call(EditMessage { message: saved.id, text: Uuid::new_v4().to_string(), blocks: Some(saved.blocks) }).await.unwrap();
}

/// Disabling a command during its callback prevents the pending channel post.
#[sqlx::test]
async fn disabled_command_cannot_post(db: PgPool) {
    let receiver = LocalReceiver::start().await;
    let (addr, _) = start_server(db, &receiver, AppEventsOptions::default()).await;
    let owner = Person::founder(&addr, "Ada").await;
    let channel = owner.channel("general").await;
    let (app, bot, _) = create_bot_person(&owner, vec![BotScope::Commands], "ShipBot").await;
    owner
        .call(CreateCommand {
            app,
            name: "ship".into(),
            description: "Ship".into(),
            usage_hint: String::new(),
            url: receiver.url("/command"),
        })
        .await
        .unwrap();
    let (arrived, release) =
        receiver.pause(&CommandResponse { response_type: ResponseType::InChannel, text: Uuid::new_v4().to_string(), blocks: vec![] });
    let (disabled, ()) =
        tokio::join!(owner.refused(RunCommand { command: "ship".into(), text: String::new(), channel, thread: None }), async {
            tokio::time::timeout(PATIENCE, arrived.notified()).await.unwrap();
            owner.call(rivet_core::apps::SetEnabled { app, enabled: false }).await.unwrap();
            release.notify_one();
        });
    assert_eq!(disabled, ErrorCode::Forbidden);
    let history = owner.call(History { channel, thread: None, from: Anchor::Latest, limit: 20 }).await.unwrap();
    assert!(!history.messages.iter().any(|m| m.author == bot && m.kind.is_user()));
}

/// Interactive message actions (`interactions.act`), stale action after edit, invalid option
/// refusal, `update_message`, `ephemeral`, and full modal lifecycle (single-use trigger,
/// `views.open`, `views.update`, `modals.get`, field errors, clean submit, and `view_closed`).
#[sqlx::test]
async fn interactions_and_modals_lifecycle(db: PgPool) {
    let receiver = LocalReceiver::start().await;
    let opts = AppEventsOptions { trigger_ttl: Duration::from_secs(30), ..AppEventsOptions::default() };
    let (addr, clock) = start_server(db, &receiver, opts).await;

    let owner = Person::founder(&addr, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;
    let general = owner.channel("general").await;

    let (app_id, bot_member, bot) = create_bot_person(&owner, vec![BotScope::MessagesWrite, BotScope::Interactions], "FlowBot").await;
    owner.call(InviteToChannel { channel: general, members: vec![bot_member] }).await.unwrap();

    let inter = owner.call(SetInteractions { app: app_id, url: Some(receiver.url("/interact")) }).await.unwrap();
    let secret = inter.signing_secret.unwrap();
    assert_eq!(owner.call(GetInteractions { app: app_id }).await.unwrap().url.as_deref(), Some(receiver.url("/interact").as_str()));

    let msg = bot
        .call(Post {
            channel: general,
            text: "Approve release?".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Text,
            blocks: vec![
                Block::Section {
                    block_id: Some("sec".into()),
                    text: Some(TextObject::mrkdwn("Pick an environment")),
                    fields: vec![],
                    accessory: Some(SectionAccessory::StaticSelect(StaticSelectElement {
                        action_id: "env".into(),
                        placeholder: None,
                        options: vec![
                            SelectOption { text: TextObject::plain("Staging"), value: "staging".into(), description: None },
                            SelectOption { text: TextObject::plain("Prod"), value: "prod".into(), description: None },
                        ],
                        initial_option: None,
                        confirm: None,
                    })),
                },
                Block::Actions {
                    block_id: Some("act".into()),
                    elements: vec![ButtonElement {
                        action_id: "open_form".into(),
                        text: TextObject::plain("Configure"),
                        value: Some("cfg_1".into()),
                        url: None,
                        style: Some(ButtonStyle::Primary),
                        confirm: None,
                    }]
                    .into_iter()
                    .map(ActionElement::Button)
                    .collect(),
                },
            ],
        })
        .await
        .unwrap();

    // Invalid option value is refused before calling the app.
    assert_eq!(
        owner
            .refused(Act {
                message: msg.id,
                block_id: "sec".into(),
                action_id: "env".into(),
                value: ActionValue::StaticSelect { selected: "invalid_option".into() },
            })
            .await,
        ErrorCode::Invalid
    );
    assert!(receiver.captured().is_empty());

    // 1. Interaction answering with `update_message`.
    receiver.push_json(
        StatusCode::OK,
        &InteractionResponse::UpdateMessage {
            text: Some("Environment: staging".into()),
            blocks: Some(vec![Block::Actions {
                block_id: Some("act".into()),
                elements: vec![ActionElement::Button(ButtonElement {
                    action_id: "open_form".into(),
                    text: TextObject::plain("Configure"),
                    value: Some("cfg_1".into()),
                    url: None,
                    style: Some(ButtonStyle::Primary),
                    confirm: None,
                })],
            }]),
        },
    );
    let act1 = owner
        .call(Act {
            message: msg.id,
            block_id: "sec".into(),
            action_id: "env".into(),
            value: ActionValue::StaticSelect { selected: "staging".into() },
        })
        .await
        .unwrap();
    assert_eq!(act1.message.as_ref().unwrap().text, "Environment: staging");

    // 2. Old action (`sec`/`env`) was removed by the update, so using it now is refused!
    assert_eq!(
        owner
            .refused(Act {
                message: msg.id,
                block_id: "sec".into(),
                action_id: "env".into(),
                value: ActionValue::StaticSelect { selected: "staging".into() },
            })
            .await,
        ErrorCode::NotFound
    );

    let button = Act {
        message: msg.id,
        block_id: "act".into(),
        action_id: "open_form".into(),
        value: ActionValue::Button { value: Some("cfg_1".into()) },
    };
    receiver.push_json(
        StatusCode::OK,
        &InteractionResponse::UpdateMessage { text: Some("x".repeat(rivet_core::message::MAX_TEXT + 1)), blocks: None },
    );
    assert_eq!(owner.refused(button.clone()).await, ErrorCode::Invalid);

    // 3. Connect gateways for Ada (acting user) and Bob (bystander) to verify private modal signals.
    let mut ada_gw = owner.listen().await;
    let mut bob_gw = bob.listen().await;

    // Trigger interaction returning empty Ack so the bot opens a modal with `views.open` using `trigger_id`.
    receiver.push_plain(StatusCode::OK, "");
    owner
        .call(Act {
            message: msg.id,
            block_id: "act".into(),
            action_id: "open_form".into(),
            value: ActionValue::Button { value: Some("cfg_1".into()) },
        })
        .await
        .unwrap();
    let cap = receiver.captured().pop().unwrap();
    assert_eq!(cap.path, "/interact");
    assert!(cap.event_id.is_some());
    assert!(verify_hmac(&secret, cap.timestamp.as_deref().unwrap(), &cap.raw_body, cap.signature.as_deref().unwrap()));
    let AppInteractionRequest::BlockActions { trigger_id, .. } = serde_json::from_slice(&cap.raw_body).unwrap() else {
        panic!("expected block_actions");
    };

    let view_input = ModalViewInput {
        callback_id: "deploy_modal".into(),
        title: "Deploy settings".into(),
        submit: Some("Deploy".into()),
        close: Some("Cancel".into()),
        private_metadata: "secret_meta".into(),
        notify_on_close: true,
        blocks: vec![Block::Input {
            block_id: Some("version_blk".into()),
            label: TextObject::plain("Release tag"),
            element: InputElement::PlainTextInput(PlainTextInputElement {
                action_id: "version_in".into(),
                placeholder: Some(TextObject::plain("v2.4.0")),
                initial_value: None,
                multiline: false,
                min_length: Some(2),
                max_length: Some(32),
            }),
            hint: None,
            optional: false,
            dispatch_action: false,
        }],
    };
    let modal = bot.call(OpenModal { trigger_id: trigger_id.clone(), view: view_input.clone() }).await.unwrap();
    assert_eq!(modal.revision, 1);

    // Using the same trigger_id a second time is refused!
    assert_eq!(bot.refused(OpenModal { trigger_id, view: view_input.clone() }).await, ErrorCode::Conflict);

    // Ada receives `Signal::ModalOpened`; Bob receives nothing.
    let opened = wait_signal(&mut ada_gw, |s| match s {
        Signal::ModalOpened { modal } => Some(*modal),
        _ => None,
    })
    .await;
    assert_eq!(opened.id, modal.id);
    bob_gw.assert_no_events().await;

    let input = ActModal {
        modal: modal.id,
        revision: 1,
        block_id: "version_blk".into(),
        action_id: "version_in".into(),
        value: ActionValue::PlainTextInput { value: "v2".into() },
    };
    assert_eq!(owner.refused(input.clone()).await, ErrorCode::NotFound);

    // Bot updates the modal (`views.update`) and Ada can fetch it after reconnect (`modals.get`).
    let mut updated_view = view_input.clone();
    if let Block::Input { dispatch_action, .. } = &mut updated_view.blocks[0] {
        *dispatch_action = true;
    }
    updated_view.blocks.extend(msg.blocks.clone());
    updated_view.title = "Deploy settings v2".into();
    let updated_modal = bot.call(UpdateModal { modal: modal.id, expected_revision: Some(1), view: updated_view }).await.unwrap();
    assert_eq!(updated_modal.revision, 2);
    assert_eq!(owner.call(GetModal { modal: modal.id }).await.unwrap().title, "Deploy settings v2");
    assert_eq!(bob.refused(GetModal { modal: modal.id }).await, ErrorCode::NotFound);

    assert_eq!(owner.refused(input.clone()).await, ErrorCode::Conflict);
    let mut input = ActModal { revision: 2, ..input };
    assert_eq!(bob.refused(input.clone()).await, ErrorCode::NotFound);
    owner.call(input.clone()).await.unwrap();
    let cap = receiver.captured().pop().unwrap();
    assert!(verify_hmac(&secret, cap.timestamp.as_deref().unwrap(), &cap.raw_body, cap.signature.as_deref().unwrap()));
    let AppInteractionRequest::ViewActions { modal_id, revision, action, .. } = serde_json::from_slice(&cap.raw_body).unwrap() else {
        panic!("expected modal action")
    };
    assert_eq!((modal_id, revision), (modal.id, 2));
    assert_eq!(action.action_id, input.action_id);
    input.value = ActionValue::Button { value: None };
    assert_eq!(owner.refused(input).await, ErrorCode::Invalid);
    owner
        .call(ActModal {
            modal: modal.id,
            revision: 2,
            block_id: button.block_id.clone(),
            action_id: button.action_id.clone(),
            value: button.value.clone(),
        })
        .await
        .unwrap();
    owner
        .call(ActModal {
            modal: modal.id,
            revision: 2,
            block_id: "sec".into(),
            action_id: "env".into(),
            value: ActionValue::StaticSelect { selected: "prod".into() },
        })
        .await
        .unwrap();

    let submission = SubmitModal {
        modal: modal.id,
        values: BTreeMap::from([(
            "version_blk".into(),
            BTreeMap::from([("version_in".into(), ActionValue::PlainTextInput { value: "v2".into() })]),
        )]),
    };
    receiver.push_plain(StatusCode::BAD_GATEWAY, "");
    assert_eq!(owner.refused(submission.clone()).await, ErrorCode::Invalid);
    let before = receiver.captured().len();
    let (arrived, release) = receiver.pause(&ViewSubmissionResponse::Update { view: view_input.clone() });
    let (late, ()) = tokio::join!(owner.refused(submission.clone()), async {
        tokio::time::timeout(PATIENCE, arrived.notified()).await.unwrap();
        assert_eq!(owner.refused(submission.clone()).await, ErrorCode::Conflict);
        bot.call(UpdateModal { modal: modal.id, expected_revision: Some(2), view: view_input.clone() }).await.unwrap();
        release.notify_one();
    });
    assert_eq!(late, ErrorCode::Conflict);
    assert_eq!(receiver.captured().len(), before + 1);
    assert_eq!(owner.call(GetModal { modal: modal.id }).await.unwrap().revision, 3);

    let (arrived, release) = receiver.pause(&ViewSubmissionResponse::Clear);
    let (disabled, ()) = tokio::join!(owner.refused(submission.clone()), async {
        tokio::time::timeout(PATIENCE, arrived.notified()).await.unwrap();
        owner.call(rivet_core::apps::SetEnabled { app: app_id, enabled: false }).await.unwrap();
        release.notify_one();
    });
    assert_eq!(disabled, ErrorCode::Forbidden);
    owner.call(rivet_core::apps::SetEnabled { app: app_id, enabled: true }).await.unwrap();

    // A successful retry can replace the view and return its new revision.
    receiver.push_json(StatusCode::OK, &ViewSubmissionResponse::Update { view: view_input.clone() });
    let next = owner.call(submission).await.unwrap();
    assert!(matches!(next, SubmitModalOutput::Updated { modal } if modal.revision == 4));

    // Submit with app returning per-field errors keeps the modal open.
    receiver.push_json(
        StatusCode::OK,
        &ViewSubmissionResponse::Errors { errors: BTreeMap::from([("version_blk".into(), "Tag must start with v".into())]) },
    );
    let err_out = owner
        .call(SubmitModal {
            modal: modal.id,
            values: BTreeMap::from([(
                "version_blk".into(),
                BTreeMap::from([("version_in".into(), ActionValue::PlainTextInput { value: "2.4".into() })]),
            )]),
        })
        .await
        .unwrap();
    assert_eq!(err_out, SubmitModalOutput::Errors { errors: BTreeMap::from([("version_blk".into(), "Tag must start with v".into())]) });

    // Submit again with valid tag -> app returns `Clear` and modal closes.
    receiver.push_json(StatusCode::OK, &ViewSubmissionResponse::Clear);
    let ok_out = owner
        .call(SubmitModal {
            modal: modal.id,
            values: BTreeMap::from([(
                "version_blk".into(),
                BTreeMap::from([("version_in".into(), ActionValue::PlainTextInput { value: "v2.4".into() })]),
            )]),
        })
        .await
        .unwrap();
    assert_eq!(ok_out, SubmitModalOutput::Closed);
    let sub_cap = receiver.captured().pop().unwrap();
    assert!(verify_hmac(&secret, sub_cap.timestamp.as_deref().unwrap(), &sub_cap.raw_body, sub_cap.signature.as_deref().unwrap()));
    let AppInteractionRequest::ViewSubmission { private_metadata, callback_id, .. } = serde_json::from_slice(&sub_cap.raw_body).unwrap()
    else {
        panic!("expected view_submission");
    };
    assert_eq!(callback_id, "deploy_modal");
    assert_eq!(private_metadata, "secret_meta");
    assert_eq!(owner.refused(GetModal { modal: modal.id }).await, ErrorCode::NotFound);

    // Open a second modal via synchronous `InteractionResponse::OpenModal`, then close it to verify `view_closed`.
    receiver.push_json(StatusCode::OK, &InteractionResponse::OpenModal { view: view_input.clone() });
    let act_modal = owner
        .call(Act {
            message: msg.id,
            block_id: "act".into(),
            action_id: "open_form".into(),
            value: ActionValue::Button { value: Some("cfg_1".into()) },
        })
        .await
        .unwrap();
    let modal2 = act_modal.modal.unwrap();
    owner.call(CloseModal { modal: modal2.id }).await.unwrap();
    let closed_cap = receiver.captured().pop().unwrap();
    let AppInteractionRequest::ViewClosed { modal_id, .. } = serde_json::from_slice(&closed_cap.raw_body).unwrap() else {
        panic!("expected view_closed");
    };
    assert_eq!(modal_id, modal2.id);

    // Expired trigger is refused after advancing the clock.
    receiver.push_plain(StatusCode::OK, "");
    owner
        .call(Act {
            message: msg.id,
            block_id: "act".into(),
            action_id: "open_form".into(),
            value: ActionValue::Button { value: Some("cfg_1".into()) },
        })
        .await
        .unwrap();
    let AppInteractionRequest::BlockActions { trigger_id: expired_trigger, .. } =
        serde_json::from_slice(&receiver.captured().pop().unwrap().raw_body).unwrap()
    else {
        panic!("expected block_actions");
    };
    clock.advance(Duration::from_secs(31));
    assert_eq!(bot.refused(OpenModal { trigger_id: expired_trigger, view: view_input }).await, ErrorCode::Conflict);

    let (arrived, release) = receiver.pause(&InteractionResponse::UpdateMessage { text: Some(Uuid::new_v4().to_string()), blocks: None });
    let (disabled, ()) = tokio::join!(owner.refused(button), async {
        tokio::time::timeout(PATIENCE, arrived.notified()).await.unwrap();
        owner
            .call(rivet_core::apps::Update { app: app_id, name: None, description: None, scopes: Some(vec![BotScope::MessagesWrite]) })
            .await
            .unwrap();
        release.notify_one();
    });
    assert_eq!(disabled, ErrorCode::Forbidden);

    ada_gw.close().await;
    bob_gw.close().await;
}

/// Ephemeral messages are received only by the target member and never appear in history, search,
/// unread counts, or the durable `events` table.
#[sqlx::test]
async fn ephemeral_messages_stay_private_and_out_of_history_search_and_events(db: PgPool) {
    let receiver = LocalReceiver::start().await;
    let (addr, _) = start_server(db.clone(), &receiver, AppEventsOptions::default()).await;

    let owner = Person::founder(&addr, "Ada").await;
    let bob = owner.invite("Bob", Role::Member).await;
    let general = owner.channel("general").await;
    bob.call(Join { channel: general }).await.unwrap();

    let (app_id, bot_member, bot) = create_bot_person(&owner, vec![BotScope::Commands, BotScope::MessagesWrite], "WhisperBot").await;
    owner.call(InviteToChannel { channel: general, members: vec![bot_member] }).await.unwrap();
    owner
        .call(CreateCommand {
            app: app_id,
            name: "secret".into(),
            description: "Private tip".into(),
            usage_hint: String::new(),
            url: receiver.url("/command"),
        })
        .await
        .unwrap();

    let mut ada_gw = owner.listen().await;
    let mut bob_gw = bob.listen().await;

    let before_seq = owner.boot().await.seq;
    let secret_phrase = "ephemeral_only_token_xyz987";

    // 1. Ephemeral response from a slash command.
    receiver
        .push_json(StatusCode::OK, &CommandResponse { response_type: ResponseType::Ephemeral, text: secret_phrase.into(), blocks: vec![] });
    let out = owner.call(RunCommand { channel: general, thread: None, command: "secret".into(), text: String::new() }).await.unwrap();
    assert!(out.message.is_none());
    assert_eq!(out.ephemeral.as_ref().unwrap().text, secret_phrase);

    let got = wait_signal(&mut ada_gw, |s| match s {
        Signal::EphemeralMessage { message } if message.text == secret_phrase => Some(*message),
        _ => None,
    })
    .await;
    assert_eq!(got.recipient, owner.member());

    // 2. Direct bot `messages.postEphemeral` to Ada.
    let direct_phrase = "bot_direct_ephemeral_456";
    bot.call(PostEphemeral {
        channel: general,
        recipient: owner.member(),
        thread: None,
        text: direct_phrase.into(),
        blocks: vec![Block::Divider { block_id: None }],
    })
    .await
    .unwrap();
    let got2 = wait_signal(&mut ada_gw, |s| match s {
        Signal::EphemeralMessage { message } if message.text == direct_phrase => Some(*message),
        _ => None,
    })
    .await;
    assert_eq!(got2.blocks.len(), 1);

    // Nothing reached the event log. Check this before `assert_no_events`, which logs events of its own.
    assert_eq!(owner.boot().await.seq, before_seq);

    // Bob's gateway received nothing!
    bob_gw.assert_no_events().await;

    // Neither ephemeral message appears in history, search, unread counts, or Postgres `events`.
    let hist = owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 50 }).await.unwrap();
    assert!(!hist.messages.iter().any(|m| m.text.contains(secret_phrase) || m.text.contains(direct_phrase)));
    let found = owner
        .call(SearchMessages { query: secret_phrase.into(), zone: None, sort: Default::default(), after: None, limit: Some(20) })
        .await
        .unwrap();
    assert!(found.hits.is_empty());

    let leaked_events: i64 = sqlx::query_scalar("select count(*) from events where payload::text like $1 or payload::text like $2")
        .bind(format!("%{secret_phrase}%"))
        .bind(format!("%{direct_phrase}%"))
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(leaked_events, 0);

    ada_gw.close().await;
    bob_gw.close().await;
}

/// Deletion and retention purge blocks from `messages`, `events`, and `app_block_images`, while
/// legal holds preserve pre-edit, deleted, and expired blocks and forwards snapshot their blocks.
#[sqlx::test]
async fn blocks_deletion_retention_legal_holds_forwards_and_me_actions(db: PgPool) {
    let receiver = LocalReceiver::start().await;
    let (addr, clock, app) = start_server_with_app(db.clone(), &receiver).await;

    let owner = Person::founder(&addr, "Ada").await;
    let general = owner.channel("general").await;
    let held_ch = owner.call(CreateChannel { name: "held".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    let purge_ch = owner.call(CreateChannel { name: "purge".into(), purpose: String::new(), private: false }).await.unwrap().channel.id;
    owner.call(SetChannelRetention { channel: purge_ch, retention: Some(RetentionPolicy::Days(1)) }).await.unwrap();
    owner.call(SetChannelRetention { channel: held_ch, retention: Some(RetentionPolicy::Days(1)) }).await.unwrap();

    let (_, bot_member, bot) = create_bot_person(
        &owner,
        vec![BotScope::MessagesWrite, BotScope::MessagesRead, BotScope::FilesWrite, BotScope::FilesRead],
        "CardBot",
    )
    .await;
    for ch in [general, held_ch, purge_ch] {
        owner.call(InviteToChannel { channel: ch, members: vec![bot_member] }).await.unwrap();
    }

    let reader = owner.invite("Bea", Role::Member).await;
    let dm = owner.call(rivet_core::channel::OpenDirect { members: vec![reader.member()] }).await.unwrap().channel.id;
    let direct = owner
        .call(Post {
            channel: dm,
            text: Uuid::new_v4().to_string(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Action,
            blocks: vec![],
        })
        .await
        .unwrap();
    let entry = reader.boot().await.channels.into_iter().find(|e| e.channel.id == dm).unwrap();
    assert_eq!(entry.channel.last_seq, direct.seq);
    assert_eq!(entry.membership.mentions, 1);

    // 1. `/me` action message works with post, edit, forward, and search.
    let action_msg = owner
        .call(Post {
            channel: general,
            text: "waves to everyone".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Action,
            blocks: vec![],
        })
        .await
        .unwrap();
    assert_eq!(action_msg.kind, MessageKind::Action);
    let edited_action =
        owner.call(EditMessage { message: action_msg.id, text: "waves enthusiastically".into(), blocks: None }).await.unwrap();
    assert_eq!(edited_action.kind, MessageKind::Action);
    let action_search = owner
        .call(SearchMessages { query: "enthusiastically".into(), zone: None, sort: Default::default(), after: None, limit: Some(10) })
        .await
        .unwrap();
    assert_eq!(action_search.hits.len(), 1);

    // 2. Forward keeps a snapshot of blocks even after the original is deleted.
    let card_v1 = vec![
        Block::Header { block_id: Some("h1".into()), text: TextObject::plain("BlockV1SecretToken") },
        Block::Image {
            block_id: Some("img1".into()),
            image: BlockImage { image_url: Some(receiver.url("/image.png")), file_id: None, image: None, alt_text: "pic".into() },
            title: None,
        },
    ];
    let orig = bot
        .call(Post {
            channel: general,
            text: "card v1".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Text,
            blocks: card_v1.clone(),
        })
        .await
        .unwrap();
    let fwd = owner
        .call(Forward { message: orig.id, channel: general, thread: None, broadcast: false, text: "fyi".into(), nonce: Uuid::new_v4() })
        .await
        .unwrap();
    assert_eq!(fwd.forwarded.as_ref().unwrap().blocks.len(), 2);

    // Deleting `orig` removes its blocks, scrubs its events, and releases its image links.
    bot.call(DeleteMessage { message: orig.id }).await.unwrap();
    let orig_db_blocks: serde_json::Value =
        sqlx::query_scalar("select blocks from messages where id = $1").bind(orig.id).fetch_one(&db).await.unwrap();
    assert_eq!(orig_db_blocks, serde_json::json!([]));
    let orig_imgs: i64 =
        sqlx::query_scalar("select count(*) from message_block_images where message_id = $1").bind(orig.id).fetch_one(&db).await.unwrap();
    assert_eq!(orig_imgs, 0);
    let orig_events: i64 =
        sqlx::query_scalar("select count(*) from events where message_id = $1 and payload::text like '%BlockV1SecretToken%'")
            .bind(orig.id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(orig_events, 0);
    // Forwarded copy still keeps its snapshotted blocks.
    let hist = owner.call(History { channel: general, thread: None, from: Anchor::Latest, limit: 20 }).await.unwrap();
    let fwd_loaded = hist.messages.iter().find(|m| m.id == fwd.id).unwrap();
    assert_eq!(fwd_loaded.forwarded.as_ref().unwrap().blocks.len(), 2);

    // 3. Retention purges blocks completely from `messages`, `events`, and `app_block_images`,
    //    while a legal hold preserves both pre-edit and expired blocks!
    let hold =
        owner.call(CreateHold { name: "Audit".into(), reason: "Keep blocks".into(), target: HoldTarget::Channel(held_ch) }).await.unwrap();

    // A held forward can expire or be deleted while another channel still uses the image.
    let held_forward =
        || Forward { message: fwd.id, channel: held_ch, thread: None, broadcast: false, text: String::new(), nonce: Uuid::new_v4() };
    let deleted = owner.call(held_forward()).await.unwrap();
    owner.call(DeleteMessage { message: deleted.id }).await.unwrap();
    let expired = owner.call(held_forward()).await.unwrap();
    let Block::Image { image, .. } = &orig.blocks[1] else { panic!("expected proxy") };
    let live_path = image.image.as_deref().unwrap();
    let live_id = live_path.strip_prefix("/apps/images/").unwrap().parse::<rivet_core::FileId>().unwrap();

    let upload = bot.upload("held.png", TINY_PNG.to_vec()).await;
    let mut held_blocks = card_v1.clone();
    held_blocks[0] = Block::Header { block_id: Some("h".into()), text: TextObject::plain("HeldBeforeEdit") };
    held_blocks.push(Block::Image {
        block_id: None,
        title: None,
        image: BlockImage { image_url: None, file_id: Some(upload.id), image: None, alt_text: upload.name },
    });
    // Explicitly deleting an embedded file also keeps the held bytes.
    let removed = bot.upload("removed.png", TINY_PNG.to_vec()).await;
    let removed_post = bot
        .call(Post {
            channel: held_ch,
            text: String::new(),
            nonce: Uuid::new_v4(),
            thread: None,
            broadcast: false,
            files: vec![],
            kind: PostKind::Text,
            blocks: vec![Block::Image {
                block_id: None,
                title: None,
                image: BlockImage { image_url: None, file_id: Some(removed.id), image: None, alt_text: removed.name },
            }],
        })
        .await
        .unwrap();
    bot.call(rivet_core::file::Delete { file: removed.id }).await.unwrap();

    let held_msg = bot
        .call(Post {
            channel: held_ch,
            text: "held v1".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Text,
            blocks: held_blocks,
        })
        .await
        .unwrap();
    let Block::Image { image, .. } = &held_msg.blocks[1] else { panic!("expected proxy") };
    let path = image.image.as_deref().unwrap();
    let proxy_id = path.strip_prefix("/apps/images/").unwrap().parse::<rivet_core::FileId>().unwrap();
    bot.call(EditMessage {
        message: held_msg.id,
        text: "held v2".into(),
        blocks: Some(vec![Block::Header { block_id: Some("h".into()), text: TextObject::plain("HeldAfterEdit") }]),
    })
    .await
    .unwrap();

    let purge_msg = bot
        .call(Post {
            channel: purge_ch,
            text: "expire me".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: PostKind::Text,
            blocks: vec![
                Block::Header { block_id: Some("p".into()), text: TextObject::plain("PurgeBlockToken") },
                Block::Image {
                    block_id: Some("pi".into()),
                    image: BlockImage { image_url: Some(receiver.url("/image.png")), file_id: None, image: None, alt_text: "exp".into() },
                    title: None,
                },
            ],
        })
        .await
        .unwrap();

    // Advance past 1-day retention and run retention deterministically.
    clock.advance(Duration::from_secs(2 * 24 * 60 * 60));
    let report = enforce_retention_once(&app).await.unwrap();
    assert!(report.purged_messages >= 2);

    // Unheld purged message left zero blocks in `messages`, `events`, or `app_block_images`.
    let purge_remaining: i64 =
        sqlx::query_scalar("select count(*) from messages where id = $1").bind(purge_msg.id).fetch_one(&db).await.unwrap();
    assert_eq!(purge_remaining, 0);
    let Block::Image { image, .. } = &purge_msg.blocks[1] else { panic!("expected proxy") };
    let purge_id = image.image.as_deref().unwrap().strip_prefix("/apps/images/").unwrap().parse::<Uuid>().unwrap();
    let purge_imgs: i64 =
        sqlx::query_scalar("select count(*) from app_block_images where id = $1").bind(purge_id).fetch_one(&db).await.unwrap();
    assert_eq!(purge_imgs, 0);
    let purge_events: i64 =
        sqlx::query_scalar("select count(*) from events where payload::text like '%PurgeBlockToken%'").fetch_one(&db).await.unwrap();
    assert_eq!(purge_events, 0);

    // Legal hold preserved BOTH the pre-edit block version and the expired post-edit block version!
    let held_items = owner.call(ListHoldItems { hold: hold.id, after_message: None, after_file: None, limit: Some(20) }).await.unwrap();
    rivet_server::files::sweep_once(&db, &app.storage, Duration::ZERO).await.unwrap();
    assert_eq!(download(&owner, path).await, StatusCode::NOT_FOUND);
    for id in [deleted.id, expired.id] {
        assert!(held_items.files.iter().any(|f| f.file == live_id && f.message == Some(id)));
    }
    assert!(held_items.files.iter().any(|f| f.file == removed.id && f.message == Some(removed_post.id)));
    assert_eq!(download(&owner, &rivet_core::compliance::hold_file_path(hold.id, removed.id)).await, StatusCode::OK);
    for id in [upload.id, proxy_id] {
        assert!(held_items.files.iter().any(|f| f.file == id && f.message == Some(held_msg.id)));
        let url = rivet_core::compliance::hold_file_path(hold.id, id);
        assert_eq!(download(&owner, &url).await, StatusCode::OK);
        assert_eq!(download(&reader, &url).await, StatusCode::FORBIDDEN);
    }
    let preserved_headers: Vec<&str> = held_items
        .messages
        .iter()
        .filter(|m| m.message == held_msg.id)
        .filter_map(|m| match m.blocks.first() {
            Some(Block::Header { text: TextObject::PlainText { text, .. }, .. }) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(preserved_headers.contains(&"HeldBeforeEdit"));
    assert!(preserved_headers.contains(&"HeldAfterEdit"));

    owner.call(rivet_core::compliance::ReleaseHold { hold: hold.id }).await.unwrap();
    rivet_server::files::sweep_once(&db, &app.storage, Duration::ZERO).await.unwrap();
    assert_eq!(download(&reader, live_path).await, StatusCode::OK);
    assert_eq!(download(&owner, &rivet_core::compliance::hold_file_path(hold.id, proxy_id)).await, StatusCode::NOT_FOUND);
}
