//! Local tools for desktop agents. Only the window can run an action.

mod catalog;
#[cfg(unix)]
#[path = "unix.rs"]
mod local;
#[cfg(windows)]
#[path = "windows.rs"]
mod local;
mod names;
mod peer;
mod policy;
mod protocol;
mod read;
mod setup;
use catalog::{Groups, allowed};
use peer::Peer;
pub(crate) use policy::closed;
pub use policy::{Agent, Level};
pub(crate) use policy::{Agents, Entry, Question, Target, Test};
use policy::{Decision, absent, follow_owners, missing, refused};
pub(crate) use read::visible;
pub use setup::Connection;
pub(crate) use setup::{Client, test};
use setup::{Contact, report};

use std::io;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use schemars::{Schema, generate::SchemaSettings};
use serde::Serialize;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::actions::{self, Action, ActionError, ActionErrorCode, ActionSpec, Effect};
use crate::app::App;
use crate::backend::Window;

/// The same object carries the result and its origin in both MCP content formats.
#[derive(Serialize, schemars::JsonSchema)]
struct Output<T> {
    /// How the agent must treat text from the workspace.
    notice: &'static str,
    /// The action's typed answer.
    data: T,
}

/// Derives the input from what serde accepts and the answer from what it emits.
pub(crate) fn schemas<A: Action>() -> (Schema, Schema) {
    let mut output = SchemaSettings::default().for_serialize().into_generator();
    let mut input = schemars::schema_for!(A);
    let mut result = output.root_schema_for::<Output<A::Output>>();
    read::schemas(A::NAME, &mut input, &mut result);
    names::schemas(&mut input);
    if A::EFFECT != Effect::Read {
        input.ensure_object().entry("properties").or_insert_with(|| serde_json::json!({}))[catalog::KEY] = serde_json::json!({
            "type":"string", "minLength":1, "maxLength":KEY_CHARS,
            "description":"Use a new key for each change. Use the same key to repeat a call safely. A repeat returns the first result."
        });
    }
    (input, result)
}

/// Enough for a UUID and a label before it.
const KEY_CHARS: usize = 80;

/// Time the bridge keeps copying replies after stdin closes. Must outlast the server drain.
const BRIDGE_DRAIN_TIMEOUT: Duration = Duration::from_secs(protocol::DRAIN_TIMEOUT.as_secs() + 1);

/// The bridge has no window, saved state or logging subscriber.
///
/// `args` are the arguments after `mcp`: nothing, `--tools` with the groups to offer, or `--check` to
/// test the connection.
pub(crate) fn bridge(mut args: impl Iterator<Item = String>) {
    let mut check = false;
    let groups = match (args.next().as_deref(), args.next(), args.next()) {
        (None, ..) => Ok(Groups::default()),
        (Some("--tools"), Some(names), None) => Groups::parse(&names),
        (Some("--check"), None, None) => {
            check = true;
            Ok(Groups::default())
        }
        _ => Err("Use \"rivet mcp\", \"rivet mcp --tools messages,channels\" or \"rivet mcp --check\".".to_owned()),
    };
    let groups = match groups {
        Ok(groups) => groups,
        Err(advice) => {
            eprintln!("{advice}");
            std::process::exit(2);
        }
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("Cannot start the MCP bridge. Restart Rivet and try again.");
        return;
    };
    if check {
        let found = runtime.block_on(setup::check());
        // Nobody can read a message about a closed output, so ignore that error.
        let _ = io::Write::write_all(&mut io::stdout(), format!("{}\n", found.message).as_bytes());
        std::process::exit(i32::from(!found.ready));
    }
    runtime.block_on(async {
        // Keep the stream for the lifetime of this bridge. Stop closes it, even between calls.
        if let Ok(stream) = local::connect().await {
            let (mut read, mut write) = tokio::io::split(stream);
            // The app answers for this stream, so it must know the groups before the first request.
            if let Some(line) = protocol::announce(&groups) {
                use tokio::io::AsyncWriteExt;
                if write.write_all(line.as_bytes()).await.is_err() {
                    return;
                }
            }
            let mut input = tokio::io::stdin();
            let mut output = tokio::io::stdout();
            // A pipeline may close stdin before reading the discovery response.
            let responses = tokio::io::copy(&mut read, &mut output);
            tokio::pin!(responses);
            tokio::select! {
                _ = tokio::io::copy(&mut input,&mut write) => {
                    use tokio::io::AsyncWriteExt;
                    let _ = write.shutdown().await;
                    let _ = tokio::time::timeout(BRIDGE_DRAIN_TIMEOUT, responses).await;
                },
                _ = &mut responses => {},
            }
        } else {
            // Offline discovery remains available. Each later attempt still needs window approval.
            let _ = protocol::serve_offline(tokio::io::stdin(), tokio::io::stdout(), groups).await;
        }
    });
    // A blocked standard stream must not keep a closed session alive.
    runtime.shutdown_background();
}

/// One request from a local stream. The window never waits for a consumer.
struct Job {
    /// Identity bound to the actual peer socket.
    peer: Peer,
    /// Registry entry, never an untrusted name.
    spec: &'static ActionSpec,
    /// JSON object for the typed dispatcher.
    arguments: Value,
    /// The key of a change, once the window has moved it out of the arguments.
    key: Option<String>,
    /// The arguments of a change with a key as the agent sent them, before names became IDs.
    given: Option<Value>,
    /// The protocol creates this sender only for subscriptions.
    subscription: Option<actions::news::Subscription>,
    /// A single answer. A closed receiver means the agent left.
    reply: oneshot::Sender<Result<Value, ActionError>>,
    /// Expires when the session stops waiting.
    waiting: Weak<Wait>,
}

/// The background half of a particular generation of the listener.
#[derive(Clone)]
struct Dispatch {
    /// The kernel supplies the process ID for the accepted endpoint.
    program: String,
    /// Last strong reference goes away when the connection closes.
    stream: Arc<Wait>,
    /// Bounded queue shared by all clients.
    jobs: mpsc::Sender<Request>,
    /// Wakes Rune without adding a closure to its update queue.
    window: Window,
}

/// Wakes the window on cancellation even if the agent sends nothing else.
struct Wait {
    /// The same handle as the dispatcher.
    window: Window,
}

impl Drop for Wait {
    fn drop(&mut self) {
        if let Some(window) = self.window.get() {
            window.wake();
        }
    }
}

impl Dispatch {
    /// Tells the window why a client could not connect, so that a test of the connection can say it.
    fn refuse(&self, problem: &'static str) {
        self.notify(Request::Refused(problem));
    }

    /// Sends something that needs no room for an answer. A full queue drops it.
    fn notify(&self, request: Request) {
        if self.jobs.try_send(request).is_ok()
            && let Some(window) = self.window.get()
        {
            window.wake();
        }
    }

    /// Asks the window what the last agent did. A busy or closed window gives advice instead.
    async fn report(&self) -> Connection {
        let (reply, answer) = oneshot::channel();
        self.notify(Request::Check(reply));
        answer.await.unwrap_or_else(|_| setup::busy())
    }

    /// Offers one call without waiting for room in the window queue.
    ///
    /// # Errors
    /// Returns the action error or reports a full queue or closed window.
    async fn submit(
        &self,
        name: &str,
        spec: &'static ActionSpec,
        arguments: Value,
        subscription: Option<actions::news::Subscription>,
    ) -> Result<Value, ActionError> {
        let wait = Arc::new(Wait { window: self.window.clone() });
        let (reply, answer) = oneshot::channel();
        let job = Job {
            key: None,
            given: None,
            subscription,
            peer: self.peer(name).ok_or_else(missing)?,
            spec,
            arguments,
            reply,
            waiting: Arc::downgrade(&wait),
        };
        self.jobs.try_send(Request::Call(Box::new(job))).map_err(|_| ActionError::io("Rivet is busy. Try again later."))?;
        if let Some(window) = self.window.get() {
            window.wake();
        }
        answer.await.unwrap_or_else(|_| Err(ActionError::window_closed()))
    }
}

/// The window owns the switch and the only receiver for the current generation.
pub(crate) struct Service {
    /// Each change replaces the entire listener and all its connections.
    control: watch::Sender<Option<mpsc::Sender<Request>>>,
    /// The queue disappears synchronously when the person turns off access.
    jobs: Option<mpsc::Receiver<Request>>,
    /// The action tracker ID and caller lifetime for each deferred answer.
    pending: Vec<Pending>,
    /// Bounds aggregate calls even if a client opens a new socket for every call.
    rate: protocol::Rate,
}

impl Service {
    /// Starts a supervisor on the existing runtime. It opens no endpoint until enabled.
    pub(crate) fn start(runtime: Handle, window: Window, enabled: bool) -> Self {
        let (control, mut changes) = watch::channel(None);
        runtime.spawn(async move {
            while changes.changed().await.is_ok() {
                // Release the watch read guard before any await. A new value drops the
                // entire server future, including the listener and the client task set.
                let Some(jobs) = changes.borrow_and_update().clone() else { continue };
                let dispatch =
                    Dispatch { jobs, window: window.clone(), program: String::new(), stream: Arc::new(Wait { window: window.clone() }) };
                tokio::select! {
                    biased;
                    _ = dispatch.jobs.closed() => {}
                    result = local::Listener::bind() => {
                        if let Ok(listener) = result
                            && serve_agents(listener, dispatch.clone()).await.is_ok() {
                            continue;
                        }
                        if let Some(handle) = window.get() {
                            handle.update(move |app, _| {
                                if !dispatch.jobs.is_closed() {
                                    app.toast_error("Cannot start MCP. Check the runtime folder and close any other Rivet window.");
                                    actions::run(app, actions::preferences::SetMcp { enabled: false }, |_| {});
                                }
                            });
                        }
                    }
                }
            }
        });
        let mut service = Self { control, jobs: None, pending: Vec::new(), rate: protocol::Rate::default() };
        service.set_enabled(enabled);
        service
    }

    /// Replaces the queue so a stopped client cannot submit work after a restart.
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        if enabled == self.jobs.is_some() {
            return;
        }
        let sender = enabled.then(|| mpsc::channel(16));
        let (send, receive) = sender.unzip();
        self.jobs = receive;
        self.control.send_replace(send);
    }
}

/// Accepts independent sessions up to a fixed limit.
///
/// # Errors
/// Returns an error if the listener cannot accept another client.
async fn serve_agents(listener: local::Listener, dispatch: Dispatch) -> io::Result<()> {
    let mut agents = JoinSet::new();
    loop {
        tokio::select! {
            _ = dispatch.jobs.closed() => return Ok(()),
            Some(_) = agents.join_next(), if !agents.is_empty() => {}
            stream = listener.accept() => {
                let stream = stream?;
                #[cfg(unix)]
                let pid = stream.peer_cred().ok().and_then(|cred|cred.pid()).and_then(|p| u32::try_from(p).ok());
                #[cfg(windows)]
                let pid = stream.0.client_process_id().ok();
                // The window also connects to itself to test the endpoint. That is no news about an agent.
                let own = pid == Some(std::process::id());
                if agents.len() < 32 {
                    let mut dispatch = dispatch.clone();
                    agents.spawn(async move {
                        #[cfg(windows)]
                        let (read, write) = (&stream.0, &stream.0);
                        #[cfg(unix)]
                        let mut stream = stream;
                        #[cfg(unix)]
                        let (read, write) = stream.split();
                        let program = match pid {
                            Some(pid) => tokio::task::spawn_blocking(move || peer::program(pid)).await.ok().flatten(),
                            None => None,
                        };
                        let Some(program) = program else {
                            // The system does not always name the program that started the app.
                            if own {
                                return setup::greet(read, write).await;
                            }
                            return dispatch.refuse(setup::UNKNOWN_PROGRAM);
                        };
                        dispatch.program=program;
                        dispatch.stream=Arc::new(Wait{window:dispatch.window.clone()});
                        let _ = protocol::serve(read, write, Some(dispatch)).await;
                    });
                } else if !own {
                    dispatch.refuse(setup::TOO_MANY);
                }
            }
        }
    }
}

/// A connection announcement needs no reply. Calls keep their own cancellation handles.
enum Request {
    /// The handshake or discovery introduced this client.
    Connect(Peer),
    /// A client could not connect, for this reason.
    Refused(&'static str),
    /// `rivet mcp --check` asks for a report.
    Check(oneshot::Sender<Connection>),
    /// Run one tool. A box keeps the other variant small in the queue.
    Call(Box<Job>),
}

/// The window checks the original connection and grant on every subscription event.
pub(crate) struct StreamAccess {
    /// A weak connection reference cannot keep a disconnected client alive.
    peer: Peer,
    /// Any change ends the stream, even another level with read access.
    level: Level,
    /// Account and workspace at registration.
    target: Target,
}

impl StreamAccess {
    /// Check the same identity and workspace that the window approved at registration.
    pub(crate) fn current(&self, app: &App) -> bool {
        app.preferences.mcp
            && self.peer.stream.strong_count() > 0
            && app.agents.book.grant(&self.peer.agent).is_some_and(|(_, level)| level == self.level)
            && self.target == Target::current(app)
            && visible(app, self.target.workspace, None)
    }
}

/// A deferred result is still private until the window checks permission at delivery.
struct Pending {
    /// Action tracker key.
    id: Option<u64>,
    /// The original request, including the channel for the result.
    job: Job,
    /// Which account and destination the person authorized.
    target: Target,
    /// The decision that allowed this call.
    level: Level,
    /// The offset and size apply to visible rows only.
    page: read::Page,
    /// Dropping this sender cancels the background API future.
    _cancel: watch::Sender<()>,
    /// The callback can resolve synchronously or on a later frame.
    result: oneshot::Receiver<Result<Value, ActionError>>,
}

/// Cancel every queued question and running call immediately. No agent can invoke this.
pub(crate) fn cancel(app: &mut App) {
    app.agents.connected.clear();
    revoke_pending(app);
}

/// Invalidate approvals and in-flight requests when the person edits permissions.
pub(crate) fn revoke_pending(app: &mut App) {
    app.agents.question = None;
    actions::news::close(app);
    if let Some(service) = &mut app.mcp {
        for pending in service.pending.drain(..) {
            if let Some(transfer) = pending.id.and_then(|id| app.actions.cancel(id)) {
                app.backend.cancel_download(transfer);
            }
        }
    }
}

/// Check the lifetime of both the socket and this particular request.
fn live(job: &Job) -> bool {
    !job.reply.is_closed() && job.waiting.strong_count() > 0 && job.peer.stream.strong_count() > 0
}

/// One question at a time. Do not let repeated calls move or replace it.
///
/// An agent that already has a grant can ask more often, because each of its changes needs an answer.
fn ask(app: &mut App, peer: Peer, job: Option<Job>, level: Option<Level>, target: Target, detail: String) {
    let limit = if level.is_some() { 20 } else { 4 };
    if app.agents.question.is_some() || !app.agents.prompts.admit(limit) {
        if let Some(job) = job {
            let wait = "The person cannot answer this question yet. Wait for the answer to the last one, then try again.";
            let _ = job.reply.send(Err(ActionError::new(ActionErrorCode::Asking, wait)));
        }
        return;
    }
    app.agents.question = Some(Question {
        agent: peer.agent.clone(),
        peer,
        job,
        level,
        target,
        detail,
        id: uuid::Uuid::new_v4(),
        deadline: Instant::now() + Duration::from_secs(45),
    });
}

/// Register a stream once. A first call can arrive before the user answers the handshake.
fn connect(app: &mut App, peer: &Peer) {
    if !app.preferences.mcp || peer.stream.strong_count() == 0 {
        return;
    }
    if !app.agents.connected.iter().any(|s| s.ptr_eq(&peer.stream)) {
        app.agents.connected.push(peer.stream.clone());
        app.agents.last = Some(Contact { agent: Ok(peer.agent.clone()), at: app.now });
    }
    if app.agents.book.grant(&peer.agent).is_none() {
        ask(app, peer.clone(), None, None, Target::current(app), "Allow this agent to read messages, files and drafts?".into());
    }
}

/// Escape, the close button and expiry all refuse the request.
pub(crate) fn answer(app: &mut App, yes: bool) {
    let Some(mut q) = app.agents.question.take() else { return };
    if !app.preferences.mcp || q.peer.stream.strong_count() == 0 || app.mcp.as_ref().is_none_or(|s| s.jobs.is_none()) {
        return;
    }
    let valid = q.job.as_ref().is_none_or(live)
        && Instant::now() < q.deadline
        && q.target.account == Target::current(app).account
        && q.target.workspace == Target::current(app).workspace;
    if q.level.is_none() && app.agents.book.grant(&q.agent).is_none() && valid {
        app.agents.book.grants.push((q.agent, if yes { Level::Read } else { Level::Blocked }));
        app.agents.save();
    }
    if let Some(job) = q.job.take() {
        if yes && valid {
            run(app, job, q.level.map(|level| (level, q.target, q.detail)));
        } else {
            let _ = job.reply.send(Err(q.level.map_or_else(missing, refused)));
        }
    }
}

/// One gate decides every tool call, including calls resumed after confirmation.
fn run(app: &mut App, mut job: Job, approval: Option<(Level, Target, String)>) {
    if !app.preferences.mcp || !allowed(job.spec) || !live(&job) || app.mcp.as_ref().is_none_or(|s| s.jobs.is_none()) {
        return;
    }
    follow_owners(app);
    connect(app, &job.peer);
    let Some((agent, level)) = app.agents.book.grant(&job.peer.agent) else {
        if let Some(q) = &mut app.agents.question
            && q.peer.stream.ptr_eq(&job.peer.stream)
            && q.agent == job.peer.agent
            && q.job.is_none()
            && q.level.is_none()
        {
            q.job = Some(job);
        } else {
            let _ = job.reply.send(Err(missing()));
        }
        return;
    };
    let effect = job.spec.effect_for(&job.arguments);
    let decision = level.decide(effect);
    if decision == Decision::Refuse {
        let error = if effect == Effect::Local && level != Level::Blocked {
            ActionError::new(ActionErrorCode::NotAllowed, "Only the person can change this, at the window.")
        } else {
            refused(level)
        };
        let _ = job.reply.send(Err(error));
        return;
    }
    if job.spec.name == "workspaces.update_settings" && !job.arguments["local_agents"].is_null() {
        // An agent must not open or close its own way into the workspace.
        let _ = job.reply.send(Err(ActionError::new(ActionErrorCode::NotAllowed, "Only the person can change this, at the window.")));
        return;
    }
    if job.spec.effect != Effect::Read
        && let Some(key) = job.arguments.as_object_mut().and_then(|fields| fields.remove(catalog::KEY))
    {
        job.key = key.as_str().filter(|key| policy::plain(key, KEY_CHARS)).map(str::to_owned);
        if job.key.is_none() {
            let _ = job.reply.send(Err(ActionError::invalid("Use a key with 1 to 80 plain characters.")));
            return;
        }
    }
    if job.key.is_some() && job.given.is_none() {
        job.given = Some(job.arguments.clone());
    }
    // The question, the record of repeats and the gate below then see the same IDs as the action.
    if let Some(known) = app.agents.resolved(agent, &job) {
        job.arguments = known;
    } else if let Some(schema) = protocol::input_schema(job.spec)
        && let Err(error) = names::resolve(app, schema, &mut job.arguments)
    {
        let _ = job.reply.send(Err(error));
        return;
    }
    if let Some(answer) = app.agents.repeated(app, agent, &job) {
        let _ = job.reply.send(answer);
        return;
    }
    if job.spec.name == "files.download"
        && let Some(file) = job.arguments["file"].as_str().and_then(|id| id.parse().ok())
    {
        // A file can appear in an open timeline before the agent asks for a file listing.
        app.sync_known_origins_for(file);
    }
    let Some(target) = app.agents.book.target(app, job.spec, &job.arguments) else {
        let _ = job.reply.send(Err(absent(app)));
        return;
    };
    if approval.as_ref().is_some_and(|(old, place, _)| *old != level || *place != target) {
        let _ = job.reply.send(Err(missing()));
        return;
    }
    if decision == Decision::Confirm {
        let Some(detail) = policy::describe(app, target, &job) else {
            let _ = job.reply.send(Err(missing()));
            return;
        };
        match approval {
            None => return ask(app, job.peer.clone(), Some(job), Some(level), target, detail),
            Some((_, _, shown)) if shown != detail => {
                let _ = job.reply.send(Err(missing()));
                return;
            }
            _ => {}
        }
    }
    let page = match read::Page::prepare(&mut job) {
        Ok(page) => page,
        Err(error) => {
            let _ = job.reply.send(Err(error));
            return;
        }
    };
    app.agents.started(agent, &job, target);
    policy::server_key(&mut job);
    // Only a deferred action receives a tracker ID. Never cancel a previous window action.
    let before = app.actions.last_id();
    let (done, result) = oneshot::channel();
    let (cancel, rx) = watch::channel(());
    if let crate::backend::Backend::Live(backend) = &mut app.backend {
        backend.agent = Some(rx);
    }
    if let Some(subscription) = job.subscription.take() {
        let access = StreamAccess { peer: job.peer.clone(), level, target };
        let _ = done.send(actions::news::subscribe(app, subscription, access).map(|()| serde_json::json!({})));
    } else {
        actions::run_json(app, job.spec.name, job.arguments.clone(), move |answer| {
            let _ = done.send(answer);
        });
    }
    if let crate::backend::Backend::Live(backend) = &mut app.backend {
        backend.agent = None;
    }
    let id = app.actions.last_id();
    let pending = Pending { page, id: (id != before).then_some(id), job, level, target, result, _cancel: cancel };
    finish(app, pending);
}

/// Deliver only to the original caller, under the current visibility rules.
fn finish(app: &mut App, mut pending: Pending) {
    follow_owners(app);
    let job = &pending.job;
    let grant = app.agents.book.grant(&job.peer.agent);
    let reads = job.spec.effect == Effect::Read;
    if !app.preferences.mcp
        || !live(job)
        || grant.map(|(_, level)| level) != Some(pending.level)
        || !(if reads {
            app.agents.book.target(app, job.spec, &job.arguments).is_some_and(|now| now.continues(pending.target))
        } else {
            app.agents.book.still_open(app, pending.target)
        })
    {
        if let Some(id) = pending.id {
            if let Some(transfer) = app.actions.cancel(id) {
                app.backend.cancel_download(transfer);
            }
            actions::news::cancel(app, id);
        }
        if live(job) {
            let _ = pending.job.reply.send(Err(missing()));
        }
        return;
    }
    let result = match pending.result.try_recv() {
        Ok(value) => value,
        Err(oneshot::error::TryRecvError::Empty) => {
            if let Some(service) = &mut app.mcp {
                service.pending.push(pending);
            }
            return;
        }
        Err(_) => return,
    };
    if let Some((agent, _)) = grant {
        app.agents.ended(agent, job, &result);
    }
    if let Ok(value) = &result {
        app.agents.book.learn(value);
        app.agents.book.notice(value);
        if job.spec.name == "files.upload" {
            app.agents.book.uploaded(value);
        }
    }
    let result = result.and_then(|value| {
        if !reads {
            return app.agents.book.result(value);
        }
        // Re-check the target after learning any document owner from the answer so a first-use
        // `lists.get` cannot release a list whose channel was excluded or lost in flight.
        let resolved = app.agents.book.target(app, job.spec, &job.arguments).ok_or_else(missing)?;
        pending.target = resolved;
        let mut data = app.agents.book.visible(value)?;
        pending.page.present(app, resolved, job.spec.name, &mut data)?;
        app.agents.book.visible(data)
    });
    if let (Some((agent, _)), Ok(data)) = (grant, &result) {
        app.agents.record(Entry { agent, action: job.spec.name.into(), at: app.now, target: pending.target.result(data) });
    }
    let _ = pending.job.reply.send(result);
}

/// Runs at most two new actions per frame. Expiry works even if no other request arrives.
pub(crate) fn poll(app: &mut App, tx: &mut rune::Tx) -> bool {
    let Some(service) = &mut app.mcp else { return false };
    let before = (app.agents.connected(), app.agents.question.as_ref().map(|q| q.id));
    // Move the bounded list out so completion can borrow the whole app. Unfinished calls return to it.
    let count = service.pending.len();
    for call in std::mem::take(&mut service.pending) {
        finish(app, call);
    }
    let mut changed = app.mcp.as_ref().is_some_and(|s| s.pending.len() != count);
    app.agents.connected.retain(|s| s.strong_count() > 0);
    if let Some(q) = &app.agents.question
        && (Instant::now() >= q.deadline || q.peer.stream.strong_count() == 0 || q.job.as_ref().is_some_and(|job| !live(job)))
    {
        answer(app, false);
    }
    for _ in 0..2 {
        let Some(service) = &mut app.mcp else { break };
        let Some(request) = service.jobs.as_mut().and_then(|jobs| jobs.try_recv().ok()) else { break };
        if !service.rate.admit(240) || service.pending.len() >= 16 {
            if let Request::Call(job) = request {
                let _ = job.reply.send(Err(ActionError::io("Rivet is busy. Try again later.")));
            }
            continue;
        }
        changed = true;
        match request {
            Request::Connect(peer) => connect(app, &peer),
            Request::Refused(problem) => app.agents.last = Some(Contact { agent: Err(problem), at: app.now }),
            Request::Check(reply) => {
                let _ = reply.send(report(app));
            }
            Request::Call(job) => run(app, *job, None),
        }
    }
    if let Some(q) = &app.agents.question {
        tx.wake_after(q.deadline.saturating_duration_since(Instant::now()));
    }
    if app.mcp.as_ref().and_then(|s| s.jobs.as_ref()).is_some_and(|jobs| !jobs.is_empty()) {
        tx.wake_after(Duration::ZERO);
    }
    changed || before != (app.agents.connected(), app.agents.question.as_ref().map(|q| q.id))
}

/// Draw a connection without opening a local endpoint. Only demo apps have no service.
pub(crate) fn example(app: &mut App, question: bool) {
    let agent = Agent { name: "Desk assistant".into(), program: "/usr/local/bin/desk-assistant".into() };
    app.preferences.mcp = true;
    app.agents.connected.push(Weak::new());
    if question {
        let peer = Peer { agent, stream: Weak::new() };
        ask(app, peer, None, None, Target::current(app), "Allow this agent to read messages, files and drafts?".into());
    } else {
        app.agents.book.grants.push((agent, Level::Read));
    }
}

#[cfg(test)]
mod end_to_end;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod write_tests;
