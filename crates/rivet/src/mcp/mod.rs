//! Local tools for desktop agents. Only the window can run an action.

#[cfg(unix)]
#[path = "unix.rs"]
mod local;
#[cfg(windows)]
#[path = "windows.rs"]
mod local;
mod protocol;
mod read;
pub(crate) use read::visible;

use std::io;
use std::sync::{Arc, Weak};
use std::time::Duration;

use schemars::{Schema, generate::SchemaSettings};
use serde::Serialize;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::actions::{self, Action, ActionError, ActionSpec, Effect};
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
    (input, result)
}

/// The single authorization rule for discovery, protocol dispatch and the final window check.
fn allowed(spec: &ActionSpec) -> bool {
    spec.effect == Effect::Read
}

/// The bridge has no window, saved state or logging subscriber.
pub(crate) fn bridge() {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
        eprintln!("Cannot start the MCP bridge. Restart Rivet and try again.");
        return;
    };
    let _ = runtime.block_on(protocol::serve(tokio::io::stdin(), tokio::io::stdout(), None));
    // A blocked standard stream must not keep a closed session alive.
    runtime.shutdown_background();
}

/// One request from a local stream. The window never waits for a consumer.
struct Job {
    /// Registry entry, never an untrusted name.
    spec: &'static ActionSpec,
    /// JSON object for the typed dispatcher.
    arguments: Value,
    /// A single answer. A closed receiver means the agent left.
    reply: oneshot::Sender<Result<Value, ActionError>>,
    /// Expires when the session stops waiting.
    waiting: Weak<Wait>,
}

/// The background half of a particular generation of the listener.
#[derive(Clone)]
struct Dispatch {
    /// Bounded queue shared by all clients.
    jobs: mpsc::Sender<Job>,
    /// Wakes Rune without adding a closure to its update queue.
    window: Window,
}

/// Wakes the window on cancellation even if the agent sends nothing else.
struct Wait {
    /// Only subscription setup carries a stream. The client cannot supply a sender.
    stream: Option<actions::news::Subscription>,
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
    /// Offers one call without waiting for room in the window queue.
    ///
    /// # Errors
    /// Returns the action error or reports a full queue or closed window.
    async fn call(&self, spec: &'static ActionSpec, arguments: Value) -> Result<Value, ActionError> {
        self.submit(spec, arguments, None).await
    }

    /// Shares the queue and the window permission check with subscriptions.
    async fn submit(
        &self,
        spec: &'static ActionSpec,
        arguments: Value,
        stream: Option<actions::news::Subscription>,
    ) -> Result<Value, ActionError> {
        let wait = Arc::new(Wait { stream, window: self.window.clone() });
        let (reply, answer) = oneshot::channel();
        let job = Job { spec, arguments, reply, waiting: Arc::downgrade(&wait) };
        self.jobs.try_send(job).map_err(|_| ActionError::io("Rivet is busy. Try again later."))?;
        if let Some(window) = self.window.get() {
            window.wake();
        }
        answer.await.unwrap_or_else(|_| Err(ActionError::window_closed()))
    }
}

/// The window owns the switch and the only receiver for the current generation.
pub(crate) struct Service {
    /// Each change replaces the entire listener and all its connections.
    control: watch::Sender<Option<mpsc::Sender<Job>>>,
    /// The queue disappears synchronously when the person turns off access.
    jobs: Option<mpsc::Receiver<Job>>,
    /// The action tracker ID and caller lifetime for each deferred answer.
    pending: Vec<read::Pending>,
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
                let dispatch = Dispatch { jobs, window: window.clone() };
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
                if agents.len() < 32 {
                    let dispatch = dispatch.clone();
                    agents.spawn(async move {
                        #[cfg(windows)]
                        let (read, write) = (&stream.0, &stream.0);
                        #[cfg(unix)]
                        let (read, write) = tokio::io::split(stream);
                        let _ = protocol::serve(read, write, Some(dispatch)).await;
                    });
                }
            }
        }
    }
}

/// Runs up to two actions per frame. The window owns the receiver and takes no shared lock.
pub(crate) fn poll(app: &mut App, tx: &mut rune::Tx) {
    read::finish(app);
    for _ in 0..2 {
        let Some(service) = &mut app.mcp else { return };
        let Some(job) = service.jobs.as_mut().and_then(|jobs| jobs.try_recv().ok()) else { return };
        if !service.rate.admit(240) || service.pending.len() >= 16 {
            let _ = job.reply.send(Err(ActionError::io("Rivet is busy. Try again later.")));
            continue;
        }
        run(app, job);
    }
    if app.mcp.as_ref().and_then(|s| s.jobs.as_ref()).is_some_and(|jobs| !jobs.is_empty()) {
        tx.wake_after(Duration::ZERO);
    }
}

/// Checks permission again at the trust boundary, including for a direct socket client.
fn run(app: &mut App, job: Job) {
    if !app.preferences.mcp || !allowed(job.spec) || job.reply.is_closed() || job.waiting.upgrade().is_none() {
        return;
    }
    read::start(app, job);
}

#[cfg(test)]
mod tests {
    //! The window enforces permissions independently of the protocol.
    use super::*;
    use crate::backend::Backend;
    use crate::demo;
    use serde_json::json;

    /// A forged queue entry cannot change preferences or read while MCP is off.
    #[test]
    fn refuse_at_window() {
        let mut app = demo::app(Backend::null());
        let wait = Arc::new(Wait { stream: None, window: Default::default() });
        for (enabled, name) in [(false, "preferences.get"), (true, "preferences.set_mcp"), (true, "messages.send")] {
            app.preferences.mcp = enabled;
            let (reply, mut rx) = oneshot::channel();
            run(
                &mut app,
                Job { spec: actions::find(name).unwrap(), arguments: json!({"enabled":false}), reply, waiting: Arc::downgrade(&wait) },
            );
            assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
            assert_eq!(app.preferences.mcp, enabled);
        }
    }

    /// A burst of three calls must leave work for the next frame.
    #[test]
    fn frame_budget() {
        let mut app = demo::app(Backend::null());
        let (control, changes) = watch::channel(None);
        let mut service = Service { control, jobs: None, pending: Vec::new(), rate: Default::default() };
        service.set_enabled(true);
        let jobs = changes.borrow().clone().unwrap();
        app.mcp = Some(service);
        app.preferences.mcp = true;
        let wait = Arc::new(Wait { stream: None, window: Default::default() });
        let mut answers = Vec::new();
        for _ in 0..3 {
            let (reply, rx) = oneshot::channel();
            answers.push(rx);
            let job = Job { spec: actions::find("preferences.get").unwrap(), arguments: json!({}), reply, waiting: Arc::downgrade(&wait) };
            assert!(jobs.try_send(job).is_ok());
        }
        poll(&mut app, &mut rune::Tx::default());
        assert!(answers[0].try_recv().unwrap().is_ok());
        assert!(answers[1].try_recv().unwrap().is_ok());
        assert_eq!(answers[2].try_recv(), Err(oneshot::error::TryRecvError::Empty));
        poll(&mut app, &mut rune::Tx::default());
        assert!(answers[2].try_recv().unwrap().is_ok());
    }

    /// Downloads require write access. Exercise cancellation through the typed action directly.
    #[test]
    fn cancelled_wait_stops_download() {
        let mut app = demo::app(Backend::null());
        let (control, _) = watch::channel(None);
        app.mcp = Some(Service { control, jobs: None, pending: Vec::new(), rate: Default::default() });
        app.preferences.mcp = true;
        let file = rivet_core::samples::file().id;
        let action = actions::files::DownloadFile { file, name: None, dest_dir: Some(".".into()), expected_size: None };
        actions::run(&mut app, action, |_| {});
        let pending = app.backend.take_download_for(file).unwrap();
        let (reply, _answer) = oneshot::channel();
        let job = Job { spec: actions::find("files.download").unwrap(), arguments: json!({}), reply, waiting: Weak::new() };
        let cancelled = read::Pending::new(&app, job, oneshot::channel().1);
        app.mcp.as_mut().unwrap().pending.push(cancelled);
        poll(&mut app, &mut rune::Tx::default());
        assert!(pending.is_cancelled());
    }
}
