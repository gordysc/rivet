//! A server, and people who use it.

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use rivet_core::account::{Secret, Session, SignUp};
use rivet_core::channel::{MarkRead, OpenDirect};
use rivet_core::event::{ClientFrame, ServerFrame};
use rivet_core::message::{Message, Post};
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::workspace::{AcceptInvite, Boot, BootOutput, Create, CreateInvite, Role, WorkspaceEntry};
use rivet_core::{ApiError, ChannelId, ErrorCode, Event, EventSeq, MemberId, Method};
use rivet_server::App;
use rivet_server::bus::Bus;
use sqlx::PgPool;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use uuid::Uuid;

pub const PASSWORD: &str = "correct horse battery";

/// Starts a server and returns its address, such as `127.0.0.1:4000`.
pub async fn serve(db: PgPool, bus: Bus) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let app = App::new(db, bus);
    tokio::spawn(async move { axum::serve(listener, app.router()).await.unwrap() });
    address
}

/// Someone using the API. They can be signed in, and in a workspace.
#[derive(Clone, Debug)]
pub struct Person {
    pub http: reqwest::Client,
    pub address: String,
    pub token: Option<Secret>,
    pub workspace: Option<WorkspaceEntry>,
}

impl Person {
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

    pub async fn call<M: Method>(&self, request: M) -> Result<M::Output, ApiError> {
        let mut call = self.http.post(format!("http://{}/api/{}", self.address, M::NAME)).json(&request);
        if let Some(token) = &self.token {
            call = call.bearer_auth(token.expose());
        }
        if let Some(entry) = &self.workspace {
            call = call.header(WORKSPACE_HEADER, entry.workspace.id.to_string());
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

    pub async fn boot(&self) -> BootOutput {
        self.call(Boot {}).await.unwrap()
    }

    pub fn member(&self) -> MemberId {
        self.workspace.as_ref().unwrap().member_id
    }

    /// The ID of a channel they're in.
    pub async fn channel(&self, name: &str) -> ChannelId {
        self.boot().await.channels.into_iter().find(|c| c.channel.name == name).unwrap().channel.id
    }

    pub async fn post(&self, channel: ChannelId, text: &str) -> Message {
        self.call(Post { channel, text: text.into(), thread: None, broadcast: false, nonce: Uuid::new_v4() }).await.unwrap()
    }

    /// Opens the gateway and says hello.
    pub async fn connect(&self, seq: EventSeq) -> Gateway {
        let mut request = format!("ws://{}/gateway", self.address).into_client_request().unwrap();
        let headers = request.headers_mut();
        headers.insert("authorization", format!("Bearer {}", self.token.as_ref().unwrap().expose()).parse().unwrap());
        headers.insert(WORKSPACE_HEADER, self.workspace.as_ref().unwrap().workspace.id.to_string().parse().unwrap());
        let (socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let mut gateway = Gateway { socket, person: self.clone() };
        gateway.send(&ClientFrame::Hello { seq }).await;
        gateway
    }

    /// Opens the gateway from now, and waits until it's live.
    pub async fn listen(&self) -> Gateway {
        let mut gateway = self.connect(self.boot().await.seq).await;
        assert!(matches!(gateway.next().await, ServerFrame::Ready { .. }));
        gateway
    }
}

/// An open gateway connection.
pub struct Gateway {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    person: Person,
}

impl Gateway {
    pub async fn send(&mut self, frame: &ClientFrame) {
        self.socket.send(Frame::text(serde_json::to_string(frame).unwrap())).await.unwrap();
    }

    /// The next frame, which must come soon.
    pub async fn next(&mut self) -> ServerFrame {
        loop {
            let frame = timeout(Duration::from_secs(10), self.socket.next()).await.expect("a frame should have come");
            if let Frame::Text(text) = frame.expect("the gateway closed").unwrap() {
                return serde_json::from_str(&text).unwrap();
            }
        }
    }

    /// The next event, skipping anything else.
    pub async fn event(&mut self) -> (EventSeq, Event) {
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
    pub async fn assert_quiet(&mut self) {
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
                other => panic!("expected no events, got {other:?}"),
            }
        }
    }
}
