//! How the app talks to a server without waiting for it.

use std::fmt;
use std::sync::{Arc, OnceLock};

use rivet_client::api::Api;
use rivet_client::gateway::{self, GatewayHandle, Update};
use rivet_core::event::ClientFrame;
use rivet_core::{ApiError, EventSeq, Method};
use rune::AppHandle;
use tokio::runtime::Handle;

use crate::app::App;

/// The window's handle. It's filled in once the window exists, which is after the app's state does.
pub type Window = Arc<OnceLock<AppHandle<App>>>;

/// Where calls go.
pub enum Backend {
    /// Nowhere, for snapshots and tests. Remembers the names of the methods called.
    Null {
        /// What was called, oldest first.
        called: Vec<&'static str>,
    },
    /// A server.
    Live(Live),
}

/// A connection to one server.
pub struct Live {
    /// Background tokio runtime that executes HTTP calls and the gateway task.
    runtime: Handle,
    /// Shared once-initialized handle back to Rune's UI thread.
    window: Window,
    /// HTTP client configured with the current server, token, and workspace.
    api: Option<Api>,
    /// Dropping it closes the connection.
    gateway: Option<GatewayHandle>,
    /// Which gateway connection is current, so that late news from an old one is ignored.
    generation: u64,
}

impl fmt::Debug for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null { called } => f.debug_struct("Null").field("called", called).finish(),
            Self::Live(live) => f.debug_struct("Live").field("connected", &live.gateway.is_some()).finish_non_exhaustive(),
        }
    }
}

impl Backend {
    /// One that does nothing.
    #[must_use]
    pub fn null() -> Self {
        Self::Null { called: Vec::new() }
    }

    /// One that calls a server from `runtime`, and reports back to `window`.
    #[must_use]
    pub fn live(runtime: Handle, window: Window) -> Self {
        Self::Live(Live { runtime, window, api: None, gateway: None, generation: 0 })
    }

    /// Makes later calls with `api`: a server, an account and a workspace. `None` after signing out.
    pub fn set_api(&mut self, api: Option<Api>) {
        if let Self::Live(live) = self {
            live.api = api;
        }
    }

    /// What calls are made with.
    #[must_use]
    pub fn api(&self) -> Option<&Api> {
        match self {
            Self::Null { .. } => None,
            Self::Live(live) => live.api.as_ref(),
        }
    }

    /// Calls a method. `done` runs on the UI thread with the answer, some frames later.
    ///
    /// `done` is `FnOnce` because it runs once per response, and `Send + 'static` because it
    /// moves into a spawned background task before returning to the UI thread.
    pub fn call<M: Method>(&mut self, request: M, done: impl FnOnce(&mut App, Result<M::Output, ApiError>) + Send + 'static) {
        match self {
            Self::Null { called } => called.push(M::NAME),
            Self::Live(live) => {
                let Some(api) = live.api.clone() else { return };
                // Clone the `Arc` pointer so the spawned task shares the `OnceLock` handle.
                let window = Arc::clone(&live.window);
                live.runtime.spawn(async move {
                    let answer = api.call(request).await;
                    if let Some(window) = window.get() {
                        window.update(move |app, _| {
                            done(app, answer);
                            app.changed();
                        });
                    }
                });
            }
        }
    }

    /// Follows the workspace's log after `from`, in place of whatever was being followed.
    pub fn follow(&mut self, from: EventSeq) {
        let Self::Live(live) = self else { return };
        live.generation += 1;
        // Dropping the old handle closes its socket, even if there's nothing to follow in its place.
        live.gateway = None;
        let Some(api) = live.api.clone() else { return };
        let generation = live.generation;
        let window = Arc::clone(&live.window);
        // `gateway::connect` calls `tokio::spawn`, which needs a runtime active on this thread.
        // `guard` registers the runtime until `drop(guard)` runs right after `connect` returns.
        let guard = live.runtime.enter();
        let (handle, mut updates) = gateway::connect(api, from);
        drop(guard);
        live.gateway = Some(handle);
        live.runtime.spawn(async move {
            while let Some(first) = updates.recv().await {
                // One change to the window for everything that's arrived, so a burst costs one frame.
                let mut batch: Vec<Update> = vec![first];
                while let Ok(update) = updates.try_recv() {
                    batch.push(update);
                }
                let Some(window) = window.get() else { return };
                window.update(move |app, _| {
                    if app.backend.is_current(generation) {
                        batch.into_iter().for_each(|update| app.apply(update));
                        app.changed();
                    }
                });
            }
        });
    }

    /// Stops following.
    pub fn unfollow(&mut self) {
        if let Self::Live(live) = self {
            live.generation += 1;
            live.gateway = None;
        }
    }

    /// Tells the gateway something, if it's connected.
    pub fn tell(&self, frame: ClientFrame) {
        if let Self::Live(Live { gateway: Some(gateway), .. }) = self {
            gateway.send(frame);
        }
    }

    /// Does slow work, such as reading a file or the keychain, off the UI thread.
    ///
    /// Uses `spawn_blocking` so blocking OS calls do not stall tokio's async worker threads.
    pub fn background<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
        done: impl FnOnce(&mut App, T) + Send + 'static,
    ) {
        let Self::Live(live) = self else { return };
        let window = Arc::clone(&live.window);
        live.runtime.spawn_blocking(move || {
            let result = work();
            if let Some(window) = window.get() {
                window.update(move |app, _| {
                    done(app, result);
                    app.changed();
                });
            }
        });
    }

    /// Returns `true` when this backend is live and still on gateway `generation`.
    fn is_current(&self, generation: u64) -> bool {
        matches!(self, Self::Live(live) if live.generation == generation)
    }
}
