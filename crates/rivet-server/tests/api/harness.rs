//! A server, and people who use it.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use rivet_core::account::{Secret, Session, SignUp};
use rivet_core::channel::{MarkRead, OpenDirect};
use rivet_core::event::{ClientFrame, ServerFrame, Signal};
use rivet_core::file::File;
use rivet_core::message::{Message, Post};
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::workspace::{AcceptInvite, Boot, BootOutput, Create, CreateInvite, Role, WorkspaceEntry};
use rivet_core::{ApiError, ChannelId, EmojiId, ErrorCode, Event, EventSeq, FileId, MemberId, Method};
use rivet_server::App;
use rivet_server::app::AppOptions;
use rivet_server::bus::Bus;
use rivet_server::storage::Storage;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

/// Default password used by test accounts.
pub const PASSWORD: &str = "correct horse battery";
/// Test `RIVET_SECRET_KEY` (at least 32 bytes) for encrypting two-factor secrets.
pub const SECRET_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

/// How long to wait for something that must happen. A shared CI runner can be several times slower
/// than usual, and a test that passes never waits this long.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// Opens a separate pool for the same database. Workers can outlive the test body.
pub fn server_pool(test_db: &PgPool) -> PgPool {
    // sqlx needs a shared permit to drop the database. The test pool returns its permits
    // only when its last clone drops, so the server takes only the connection settings.
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .idle_timeout(Duration::from_secs(1))
        .connect_lazy_with((*test_db.connect_options()).clone());

    // The event lets us start closing connections as soon as sqlx starts cleanup.
    // It holds no reference to the test pool.
    let closed = test_db.close_event();
    let shutdown = pool.clone();
    tokio::spawn(async move {
        closed.await;
        shutdown.close().await;
    });
    pool
}

/// A server can keep its pool while sqlx drops the test pool and takes back its permits.
#[tokio::test]
async fn server_releases_the_test_pool() {
    // Lazy pools let us check their lifetimes without opening a connection.
    let db = PgPool::connect_lazy_with(Default::default());
    let server = server_pool(&db);
    assert!(!server.is_closed());
    drop(db);
    timeout(PATIENCE, server.close_event()).await.expect("the server should close when the test pool drops");
}

/// Starts a server that keeps files in memory, and returns its address, such as `127.0.0.1:4000`.
pub async fn serve(db: PgPool, bus: Bus) -> String {
    let options = AppOptions { limit_prefix: format!("rivet:limit:test:{}", Uuid::now_v7().simple()), ..AppOptions::default() };
    serve_with(db, bus, options).await
}

/// Starts a server with custom options and returns its address.
pub async fn serve_with(db: PgPool, bus: Bus, options: AppOptions) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let db = server_pool(&db);
    let shutdown_db = db.clone();
    let app = App::with_options(db, bus, options);
    let drain = std::sync::Arc::clone(&app.drain);
    tokio::spawn(async move {
        let _ = axum::serve(listener, app.router().into_make_service_with_connect_info::<SocketAddr>())
            .with_graceful_shutdown(async move {
                while !shutdown_db.is_closed() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                drain.begin_stop();
            })
            .await;
    });
    address
}

/// Waits until Postgres reports another transaction blocked on the uncommitted update in `xid`.
pub async fn wait_for_xact_lock_waiter(db: &PgPool, xid: &str) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        let waiting: bool = sqlx::query_scalar(
            "select exists(select from pg_locks where not granted and locktype = 'transactionid' and transactionid::text = $1)",
        )
        .bind(xid)
        .fetch_one(db)
        .await
        .unwrap();
        if waiting {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "expected a request to wait on transaction {xid}");
        tokio::task::yield_now().await;
    }
}

/// A per-test mail folder that cleans itself up when dropped.
pub struct MailBox {
    /// Temporary directory owned by this test.
    dir: PathBuf,
    /// Finalised `.eml` paths already returned by [`Self::next_email`].
    seen: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
}

impl MailBox {
    /// Creates an empty temporary mail folder unique to this test.
    pub fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("rivet-test-mail-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir, seen: std::sync::Mutex::default() }
    }

    /// Path to pass into [`rivet_server::mail::Mailer::folder`].
    pub fn path(&self) -> PathBuf {
        self.dir.clone()
    }

    /// Waits for the next `.eml` file written to this folder and returns its raw text.
    pub async fn next_email(&self) -> String {
        let deadline = tokio::time::Instant::now() + PATIENCE;
        loop {
            if let Some(found) = self.take_unseen() {
                return found;
            }
            assert!(tokio::time::Instant::now() < deadline, "expected an email in {}", self.dir.display());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Number of finalized `.eml` files currently in the folder.
    pub fn count(&self) -> usize {
        eml_files(&self.dir).len()
    }

    /// Returns the raw text of the earliest `.eml` file not yet seen, if any.
    fn take_unseen(&self) -> Option<String> {
        let mut seen = self.seen.lock().unwrap();
        for path in eml_files(&self.dir) {
            if seen.insert(path.clone()) {
                return Some(std::fs::read_to_string(&path).unwrap());
            }
        }
        None
    }
}

impl Drop for MailBox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Lists finalized `.eml` files in `dir` sorted chronologically by their UUIDv7 filename.
fn eml_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("eml"))
        .collect();
    files.sort();
    files
}

/// Extracts the `XXXX-XXXX` code from a verification or password reset email.
pub fn extract_code(email_text: &str) -> String {
    email_text
        .lines()
        .map(str::trim)
        .find(|line| {
            let bytes = line.as_bytes();
            bytes.len() == 9
                && bytes[4] == b'-'
                && bytes[..4].iter().all(u8::is_ascii_alphanumeric)
                && bytes[5..].iter().all(u8::is_ascii_alphanumeric)
        })
        .unwrap_or_else(|| panic!("no code found in email:\n{email_text}"))
        .to_owned()
}

/// Starts a server backed by a temporary local folder that the test can inspect.
pub async fn serve_temp(db: PgPool, max_file_bytes: u64) -> (String, TempDir, Storage) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::local(dir.path()).unwrap();
    let limit_prefix = format!("rivet:limit:test:{}", Uuid::now_v7().simple());
    let options = AppOptions { limit_prefix, storage: storage.clone(), max_file_bytes, ..AppOptions::default() };
    let address = serve_with(db, Bus::local(), options).await;
    (address, dir, storage)
}

/// Someone using the API. They can be signed in, and in a workspace.
#[derive(Clone, Debug)]
pub struct Person {
    /// HTTP client reused across calls.
    pub http: reqwest::Client,
    /// Target server `host:port`.
    pub address: String,
    /// Active bearer token, if signed in.
    pub token: Option<Secret>,
    /// Selected workspace header, if in a workspace.
    pub workspace: Option<WorkspaceEntry>,
}

impl Person {
    /// An unauthenticated caller pointed at `address`.
    pub fn stranger(address: &str) -> Self {
        Self { http: reqwest::Client::new(), address: address.into(), token: None, workspace: None }
    }

    /// Someone with a new account, called `name`.
    pub async fn sign_up(address: &str, name: &str) -> Self {
        let mut person = Self::stranger(address);
        let email = format!("{}@example.com", name.to_lowercase().replace(' ', "."));
        let Session { token, .. } = person.call(SignUp { email, name: name.into(), password: Secret::new(PASSWORD) }).await.unwrap();
        person.token = Some(token);
        person
    }

    /// Someone with a new account who owns a new workspace.
    pub async fn founder(address: &str, name: &str) -> Self {
        let mut person = Self::sign_up(address, name).await;
        person.workspace = Some(person.call(Create { name: "Acme".into(), org_id: None }).await.unwrap());
        person
    }

    /// Someone new, invited to this person's workspace.
    pub async fn invite(&self, name: &str, role: Role) -> Self {
        let invite = self.call(CreateInvite { role, max_uses: Some(1), expires_in_days: 1 }).await.unwrap();
        let mut person = Self::sign_up(&self.address, name).await;
        person.workspace = Some(person.call(AcceptInvite { code: invite.code }).await.unwrap());
        person
    }

    /// The same person through another server.
    pub fn at(&self, address: &str) -> Self {
        Self { address: address.into(), ..self.clone() }
    }

    /// Calls a method with the caller's bearer token and workspace header, if set.
    ///
    /// # Errors
    ///
    /// Returns the server's [`ApiError`] when the HTTP status is not a success.
    pub async fn call<M: Method>(&self, request: M) -> Result<M::Output, ApiError> {
        self.call_with_headers(request, &[]).await
    }

    /// Calls a method with extra HTTP headers, such as `User-Agent` or `X-Forwarded-For`.
    pub async fn call_with_headers<M: Method>(&self, request: M, headers: &[(&str, &str)]) -> Result<M::Output, ApiError> {
        let mut call = self.http.post(format!("http://{}/api/{}", self.address, M::NAME)).json(&request);
        if let Some(token) = &self.token {
            call = call.bearer_auth(token.expose());
        }
        if let Some(entry) = &self.workspace {
            call = call.header(WORKSPACE_HEADER, entry.workspace.id.to_string());
        }
        for (name, value) in headers {
            call = call.header(*name, *value);
        }
        let response = call.send().await.unwrap();
        if response.status().is_success() { Ok(response.json().await.unwrap()) } else { Err(response.json().await.unwrap()) }
    }

    /// Makes a call that must fail, and returns why it did.
    pub async fn refused<M: Method>(&self, request: M) -> ErrorCode {
        match self.call(request).await {
            Ok(_) => panic!("{} should have been refused", M::NAME),
            Err(error) => error.code,
        }
    }

    /// Loads the workspace snapshot for this caller.
    pub async fn boot(&self) -> BootOutput {
        self.call(Boot {}).await.unwrap()
    }

    /// The caller's member ID in their active workspace.
    pub fn member(&self) -> MemberId {
        self.workspace.as_ref().unwrap().member_id
    }

    /// The ID of a channel they're in.
    pub async fn channel(&self, name: &str) -> ChannelId {
        self.boot().await.channels.into_iter().find(|c| c.channel.name == name).unwrap().channel.id
    }

    /// Posts a plain text message in `channel`.
    pub async fn post(&self, channel: ChannelId, text: &str) -> Message {
        self.call(Post {
            channel,
            text: text.into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: vec![],
            kind: Default::default(),
            blocks: Vec::new(),
        })
        .await
        .unwrap()
    }

    /// Uploads raw bytes via `POST /files?name=...`.
    pub async fn upload_raw(&self, name: &str, bytes: impl Into<reqwest::Body>) -> reqwest::Response {
        let url = reqwest::Url::parse_with_params(&format!("http://{}/files", self.address), &[("name", name)]).unwrap();
        let mut req = self.http.post(url).body(bytes);
        if let Some(token) = &self.token {
            req = req.bearer_auth(token.expose());
        }
        if let Some(entry) = &self.workspace {
            req = req.header(WORKSPACE_HEADER, entry.workspace.id.to_string());
        }
        req.send().await.unwrap()
    }

    /// Uploads bytes and returns the created [`File`].
    pub async fn upload(&self, name: &str, bytes: Vec<u8>) -> File {
        let response = self.upload_raw(name, bytes).await;
        assert!(response.status().is_success(), "upload failed with {}", response.status());
        response.json().await.unwrap()
    }

    /// Sends a `GET` request to `/files/{id}` (or `/files/{id}/thumbnail`) with optional extra headers.
    pub async fn get_file(&self, id: FileId, thumbnail: bool, headers: &[(&str, &str)]) -> reqwest::Response {
        let suffix = if thumbnail { "/thumbnail" } else { "" };
        let mut req = self.http.get(format!("http://{}/files/{id}{suffix}", self.address));
        if let Some(token) = &self.token {
            req = req.bearer_auth(token.expose());
        }
        if let Some(entry) = &self.workspace {
            req = req.header(WORKSPACE_HEADER, entry.workspace.id.to_string());
        }
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        req.send().await.unwrap()
    }

    /// Sends a `GET` request to `/emoji/{id}` with optional extra headers.
    pub async fn get_emoji(&self, id: EmojiId, headers: &[(&str, &str)]) -> reqwest::Response {
        let mut req = self.http.get(format!("http://{}/emoji/{id}", self.address));
        if let Some(token) = &self.token {
            req = req.bearer_auth(token.expose());
        }
        if let Some(entry) = &self.workspace {
            req = req.header(WORKSPACE_HEADER, entry.workspace.id.to_string());
        }
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        req.send().await.unwrap()
    }

    /// Opens the gateway without saying hello.
    pub async fn open(&self) -> Gateway {
        let mut request = format!("ws://{}/gateway", self.address).into_client_request().unwrap();
        let headers = request.headers_mut();
        headers.insert("authorization", format!("Bearer {}", self.token.as_ref().unwrap().expose()).parse().unwrap());
        headers.insert(WORKSPACE_HEADER, self.workspace.as_ref().unwrap().workspace.id.to_string().parse().unwrap());
        let (socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        Gateway { socket, person: self.clone() }
    }

    /// Opens the gateway and says hello.
    pub async fn connect(&self, seq: EventSeq) -> Gateway {
        let mut gateway = self.open().await;
        gateway.send(&ClientFrame::Hello { seq }).await;
        gateway
    }

    /// Opens the gateway from now, waits until it's live, and returns the active members from `Ready`.
    pub async fn listen_ready(&self) -> (Gateway, Vec<MemberId>) {
        let mut gateway = self.connect(self.boot().await.seq).await;
        match gateway.next().await {
            ServerFrame::Ready { active, .. } => (gateway, active),
            other => panic!("expected Ready, got {other:?}"),
        }
    }

    /// Opens the gateway from now, and waits until it's live.
    pub async fn listen(&self) -> Gateway {
        self.listen_ready().await.0
    }
}

/// An open gateway connection.
pub struct Gateway {
    /// Active WebSocket stream connected to `/gateway`.
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    /// Caller identity used by [`Self::assert_quiet`] to emit a self-only fence event.
    person: Person,
}

impl Gateway {
    /// Serialises and sends one [`ClientFrame`] over the WebSocket.
    pub async fn send(&mut self, frame: &ClientFrame) {
        self.socket.send(Frame::text(serde_json::to_string(frame).unwrap())).await.unwrap();
    }

    /// Closes the WebSocket cleanly.
    pub async fn close(mut self) {
        let _ = self.socket.close(None).await;
    }

    /// The next frame, which must come soon.
    pub async fn next(&mut self) -> ServerFrame {
        loop {
            let frame = timeout(PATIENCE, self.socket.next()).await.expect("a frame should have come");
            if let Frame::Text(text) = frame.expect("the gateway closed").unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    /// Waits for the server to send a WebSocket close frame and returns its optional payload.
    pub async fn next_close(&mut self) -> Option<CloseFrame> {
        loop {
            let frame = timeout(PATIENCE, self.socket.next()).await.expect("the gateway should have closed");
            match frame {
                Some(Ok(Frame::Close(close))) => return close,
                Some(Ok(_)) => {}
                Some(Err(error)) => panic!("gateway error while waiting for close: {error}"),
                None => panic!("gateway stream ended without a close frame"),
            }
        }
    }

    /// The next event, skipping anything else.
    ///
    /// It also skips [`Event::ActivityUpdated`], which follows most things that concern the person.
    /// Use [`Self::any_event`] to see it.
    pub async fn event(&mut self) -> (EventSeq, Event) {
        loop {
            let (seq, event) = self.any_event().await;
            if !matches!(event, Event::ActivityUpdated { .. }) {
                return (seq, event);
            }
        }
    }

    /// The next event of any kind, [`Event::ActivityUpdated`] included.
    pub async fn any_event(&mut self) -> (EventSeq, Event) {
        loop {
            if let ServerFrame::Event { seq, event } = self.next().await {
                return (seq, event);
            }
        }
    }

    /// The next message posted, skipping anything else.
    pub async fn message(&mut self) -> Message {
        loop {
            if let (_, Event::MessagePosted { message, .. }) = self.event().await {
                return message;
            }
        }
    }

    /// Waits until this connection's feed has passed the current log position, failing if any
    /// unexpected frame arrives before then.
    ///
    /// It allows [`Event::ActivityUpdated`], as [`Self::event`] does.
    ///
    /// Use this, and not a ping, to show that no event comes. The gateway answers a ping at once,
    /// so an event that is still on its way can arrive after the pong.
    pub async fn assert_quiet(&mut self) {
        self.reach_fence(|_| false).await;
    }

    /// Like [`Self::assert_quiet`], but allows presence signals.
    ///
    /// Use this when other people connected after this one. The server tells everyone about them a
    /// moment later, at a time that a test can't know.
    pub async fn assert_no_events(&mut self) {
        self.reach_fence(|frame| matches!(frame, ServerFrame::Signal { signal: Signal::Presence { .. } })).await;
    }

    /// Reads frames until the feed has passed the current log position, and fails on any frame
    /// that `allowed` doesn't accept.
    async fn reach_fence(&mut self, allowed: impl Fn(&ServerFrame) -> bool) {
        // Marking a self-DM read logs a member-only event strictly after everything already
        // committed, without sending anything to other connections in the workspace.
        let dm = self.person.call(OpenDirect { members: Vec::new() }).await.unwrap().channel.id;
        let before = self.person.boot().await.seq;
        self.person.call(MarkRead { channel: dm, seq: EventSeq::ZERO }).await.unwrap();
        loop {
            match self.next().await {
                ServerFrame::Event { seq, event: Event::MembershipUpdated { channel, .. } } if channel == dm && seq > before => return,
                ServerFrame::Event { event: Event::ChannelJoined { entry }, .. } if entry.channel.id == dm => {}
                ServerFrame::Event { event: Event::ChannelUpdated { channel }, .. } if channel.id == dm => {}
                ServerFrame::Event { event: Event::ActivityUpdated { .. }, .. } => {}
                other if allowed(&other) => {}
                other => panic!("expected no events, got {other:?}"),
            }
        }
    }
}
