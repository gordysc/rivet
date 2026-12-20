//! An agent does a whole task through the real socket, window and server.
//!
//! `scripts/test-agent-end-to-end.sh` starts the server and runs this test in CI. The window draws in
//! memory, so the test needs no desktop.

use std::collections::HashMap;
use std::sync::OnceLock;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use rivet_client::api::Api;
use rivet_client::session::SavedState;
use rivet_core::account::{Secret, SignUp};
use rivet_core::channel::Members;
use rivet_core::message::{Anchor, History, Post, PostKind};
use rivet_core::workspace::{AcceptInvite, Boot, Create, CreateInvite, Role};
use rune::Env;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
use url::Url;
use uuid::Uuid;

use super::*;
use crate::backend::Backend;
use crate::launch::{DEFAULT_SIZE, spec};

/// Enough for a slow runner. A test that passes never waits this long.
const PATIENCE: Duration = Duration::from_secs(120);

/// Makes a new account, and returns its API client and its token.
async fn sign_up(server: &Url, name: &str) -> (Api, Secret) {
    let api = Api::new(server.clone()).unwrap();
    // Each run needs new addresses, because the server keeps its data.
    let email = format!("{}@example.com", Uuid::new_v4().simple());
    let session = api.call(SignUp { email, name: name.into(), password: Secret::new("correct horse battery") }).await.unwrap();
    (api.with_token(session.token.clone()), session.token)
}

/// An agent that has finished the handshake on the socket of the app.
struct Client<S> {
    /// Answers and progress, one to a line.
    read: BufReader<ReadHalf<S>>,
    /// Requests, one to a line.
    write: WriteHalf<S>,
    /// The ID of the last request.
    last: u64,
}

impl<S: AsyncRead + AsyncWrite> Client<S> {
    /// Introduces the agent on an open stream.
    async fn start(stream: S) -> Self {
        let (read, write) = tokio::io::split(stream);
        let mut client = Self { read: BufReader::new(read), write, last: 0 };
        let hello = json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"Assistant","version":"1"}});
        client.request("initialize", hello).await;
        client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
        client
    }

    /// Writes one message.
    async fn send(&mut self, message: Value) {
        self.write.write_all(format!("{message}\n").as_bytes()).await.unwrap();
    }

    /// Sends a request and waits for its result.
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.last += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.last,"method":method,"params":params})).await;
        loop {
            let mut line = String::new();
            assert_ne!(self.read.read_line(&mut line).await.unwrap(), 0, "the app closed the stream during {method}");
            let mut answer: Value = serde_json::from_str(&line).unwrap();
            if answer["id"] == self.last {
                return answer["result"].take();
            }
        }
    }

    /// Calls a tool that must work, and returns its data.
    async fn call(&mut self, name: &str, arguments: Value) -> Value {
        let mut result = self.request("tools/call", json!({"name":name,"arguments":arguments})).await;
        assert_eq!(result["isError"], false, "{name}: {}", result["content"][0]["text"]);
        result["structuredContent"]["data"].take()
    }
}

/// The task: read what is unread, search, reply in a thread with a file, make a channel, invite a
/// person and set a status. Returns the first message, the reply and the channel.
async fn work(file: std::path::PathBuf) -> (Value, Value, Value) {
    // The app opens its socket in the background.
    let stream = loop {
        match local::connect().await {
            Ok(stream) => break stream,
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    };
    let mut agent = Client::start(stream).await;

    let unread = agent.call("channels.list", json!({"unread_only":true})).await;
    assert_eq!(unread["channels"][0]["channel"]["name"], "random");
    let history = agent.call("messages.history", json!({"channel":"#random"})).await;
    let messages = history["messages"].as_array().unwrap();
    let question = messages.iter().find(|message| message["text"] == "Who has the lighthouse budget?").unwrap();

    let found = agent.call("search.messages", json!({"query":"lighthouse"})).await;
    assert_eq!(found["hits"][0]["message"]["id"], question["id"]);

    let upload = agent.call("files.upload", json!({"path":file})).await;
    let reply = json!({"channel":"#random","thread":question["id"],"text":"Here it is.","files":[upload["id"]],"idempotency_key":"reply"});
    let sent = agent.call("messages.send", reply.clone()).await;
    // A repeat with the same key gives the same message.
    assert_eq!(agent.call("messages.send", reply).await["id"], sent["id"]);

    let mut entry = agent.call("channels.create", json!({"name":"lighthouse"})).await;
    let channel = entry["channel"]["id"].take();
    agent.call("channels.invite", json!({"channel":channel,"members":["@Grace Hopper"]})).await;
    agent.call("status.set", json!({"emoji":"bulb","text":"At the lighthouse"})).await;
    (question["id"].clone(), sent["id"].clone(), channel)
}

/// An agent that must ask for each change finishes the task while the window stays where it is.
#[test]
#[ignore = "needs a server. scripts/test-agent-end-to-end.sh starts one in CI"]
fn an_agent_finishes_a_task() {
    let server: Url = std::env::var("RIVET_TEST_SERVER").expect("the script sets the server address").parse().unwrap();
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().canonicalize().unwrap().join("budget.txt");
    std::fs::write(&file, "42").unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();

    // Ada owns the workspace and runs the app. Grace asks a question before Ada opens it.
    let (token, grace, ada) = runtime.block_on(async {
        let (ada, token) = sign_up(&server, "Ada Lovelace").await;
        let entry = ada.call(Create { name: "Acme".into(), org_id: None }).await.unwrap();
        let ada = ada.with_workspace(entry.workspace.id);
        let code = ada.call(CreateInvite { role: Role::Member, max_uses: Some(1), expires_in_days: 1 }).await.unwrap().code;
        let (grace, _) = sign_up(&server, "Grace Hopper").await;
        let joined = grace.call(AcceptInvite { code }).await.unwrap();
        let grace = grace.with_workspace(joined.workspace.id);
        let boot = grace.call(Boot {}).await.unwrap();
        let random = boot.channels.iter().find(|entry| entry.channel.name == "random").unwrap().channel.id;
        let question = Post {
            channel: random,
            text: "Who has the lighthouse budget?".into(),
            thread: None,
            broadcast: false,
            nonce: Uuid::new_v4(),
            files: Vec::new(),
            kind: PostKind::default(),
            blocks: Vec::new(),
        };
        grace.call(question).await.unwrap();
        (token, grace, entry.member_id)
    });

    let window: Window = Arc::new(OnceLock::new());
    let (handle, slot) = (runtime.handle().clone(), Arc::clone(&window));
    let app = spec().with_init(move || {
        let mut app = App::new(Backend::live(handle.clone(), Arc::clone(&slot)), SavedState::new(), Timestamp::now(), TimeZone::UTC);
        app.preferences.mcp = true;
        app.mcp = Some(Service::start(handle, slot, true));
        app
    });
    let _ = window.set(app.handle());
    let mut view = app.headless_runtime(DEFAULT_SIZE, Env::new(true, 1.0));
    view.frame(0.0);
    view.state.arrive(server, token);

    let deadline = Instant::now() + PATIENCE;
    let mut questions: HashMap<Uuid, String> = HashMap::new();
    let mut task = None;
    let mut place = None;
    loop {
        assert!(Instant::now() < deadline, "the task takes too long. Questions so far: {:?}", questions.values());
        view.frame(1.0 / 60.0);
        let app = &mut view.state;
        if task.is_none()
            && let Some(home) = &app.home
        {
            place = home.channel().map(|channel| channel.id);
            task = Some(runtime.spawn(work(file.clone())));
        }
        if let Some(question) = &mut app.agents.question {
            questions.insert(question.id, question.detail.clone());
            // The first question can hold a call. A call that runs while the level of its agent changes
            // gets no data, so take it out and run it after the change.
            let held = if question.level.is_none() { question.job.take() } else { None };
            answer(app, true);
            // The first answer lets the agent read. This person then lets it ask for changes.
            app.agents.book.grants.iter_mut().for_each(|(_, level)| *level = Level::Ask);
            if let Some(job) = held {
                run(app, job, None);
            }
        }
        if task.as_ref().is_some_and(tokio::task::JoinHandle::is_finished) {
            break;
        }
        // The answers come from other threads, so give them time between frames.
        std::thread::sleep(Duration::from_millis(5));
    }
    let (question, reply, channel) = runtime.block_on(task.unwrap()).unwrap();

    // The window did not move, and the person saw the text, the file and the name of each change.
    assert_eq!(view.state.home.as_ref().unwrap().channel().map(|channel| channel.id), place);
    for text in ["Here it is.", "budget.txt", "Grace Hopper", "At the lighthouse"] {
        assert!(questions.values().any(|detail| detail.contains(text)), "no question shows {text}");
    }

    // Grace sees all of it.
    runtime.block_on(async {
        let boot = grace.call(Boot {}).await.unwrap();
        let member = boot.members.iter().find(|member| member.id == ada).unwrap();
        assert_eq!(member.status.as_ref().unwrap().text, "At the lighthouse");
        let channel = serde_json::from_value(channel).unwrap();
        let members = grace.call(Members { channel, query: String::new(), after: None }).await.unwrap().members;
        assert_eq!(members.len(), 2);

        let thread = Some(serde_json::from_value(question).unwrap());
        let random = boot.channels.iter().find(|entry| entry.channel.name == "random").unwrap().channel.id;
        let page = grace.call(History { channel: random, thread, from: Anchor::default(), limit: 10 }).await.unwrap();
        let [_, answer] = &page.messages[..] else { panic!("the thread holds the question and one reply") };
        assert_eq!((json!(answer.id), answer.author, answer.files.len()), (reply, ada, 1));
    });
    // The socket and the window must go before the runtime that serves them.
    drop(view);
    runtime.shutdown_background();
}
