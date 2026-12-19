//! Turns [`Method`]s into routes.

use std::future::Future;
use std::net::IpAddr;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequestParts, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use rivet_core::apps::BotScope;
use rivet_core::method::Scope;
use rivet_core::{ApiError, Method};

use crate::{App, Error, Result, limits};

/// The largest request a method takes. Files have routes of their own.
const MAX_BODY: usize = 1024 * 1024;

/// Who's calling, worked out from a request's headers before its handler runs.
pub trait Caller: FromRequestParts<App, Rejection = Error> + Send + 'static {
    /// The methods this caller is right for. Giving a handler the wrong caller doesn't compile.
    const SCOPE: Scope;

    /// Verifies that this caller may invoke `method` with its declared `bot_scope` and records the
    /// requirement on `self` so later [`Actor::refresh`](crate::auth::Actor::refresh) calls enforce
    /// it again.
    ///
    /// Human callers always pass; [`Actor`](crate::auth::Actor) overrides this to enforce
    /// deny-by-default bot scopes before the handler or JSON parsing runs.
    ///
    /// # Errors
    ///
    /// When a bot token lacks the method's declared scope or the method is closed to bots.
    fn check_bot_scope(&mut self, method: &'static str, bot_scope: Option<BotScope>) -> Result<()> {
        let _ = (method, bot_scope);
        Ok(())
    }
}

/// Anyone at all: the caller of a [`Scope::Public`] method.
#[derive(Clone, Debug)]
pub struct Anyone {
    /// What their client calls itself. Nothing checks it.
    pub user_agent: String,
    /// Where the request came from, after accounting for configured reverse proxies.
    pub ip: IpAddr,
}

impl Caller for Anyone {
    const SCOPE: Scope = Scope::Public;
}

impl FromRequestParts<App> for Anyone {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, app: &App) -> Result<Self> {
        let user_agent = parts.headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or_default();
        let ip = limits::client_ip(parts, app.trusted_proxies);
        Ok(Self { user_agent: user_agent.chars().take(200).collect(), ip })
    }
}

/// Says what's wrong with some JSON, without repeating any of it: it may hold a password.
#[must_use]
pub fn explain(error: &serde_json::Error) -> String {
    let full = error.to_string();
    let place = format!("at line {} column {}", error.line(), error.column());
    if !error.is_data() {
        format!("it isn't valid JSON {place}")
    } else if full.starts_with("missing field") {
        // The field's name comes from our types, not from the request.
        full
    } else {
        format!("there's a value it can't use {place}")
    }
}

/// Metadata recorded for each RPC method registered on [`Rpc`], inspected by tests to confirm no
/// method becomes open to bots by accident.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteMeta {
    /// The method name, such as `"messages.post"`.
    pub name: &'static str,
    /// Caller authentication scope (`Public`, `Account`, or `Workspace`).
    pub scope: Scope,
    /// Required [`BotScope`], or `None` when bots are denied.
    pub bot_scope: Option<BotScope>,
}

/// The API's routes, gathered one method at a time.
#[derive(Debug, Default)]
pub struct Rpc {
    /// The routes so far. `Router<App>` is one that still waits for its [`App`] before it can serve.
    router: Router<App>,
    /// Metadata for every registered method, used by tests to audit bot-scope exposure.
    methods: Vec<RouteMeta>,
}

impl Rpc {
    /// Answers a method with `handler`, an `async fn(App, impl Caller, M) -> Result<M::Output>`.
    /// Which method it is comes from the handler's type.
    #[must_use]
    pub fn on<M, C, F, Fut>(mut self, handler: F) -> Self
    where
        M: Method,
        C: Caller,
        F: Fn(App, C, M) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = Result<M::Output>> + Send,
    {
        const { assert!(M::SCOPE as u8 == C::SCOPE as u8, "the handler's caller doesn't suit the method's scope") };
        const {
            assert!(M::BOT_SCOPE.is_none() || matches!(M::SCOPE, Scope::Workspace), "only workspace methods may declare a bot scope");
        };
        self.methods.push(RouteMeta { name: M::NAME, scope: M::SCOPE, bot_scope: M::BOT_SCOPE });
        let route = move |State(app): State<App>, mut caller: C, body: Bytes| async move {
            let response: Result<Response> = async {
                caller.check_bot_scope(M::NAME, M::BOT_SCOPE)?;
                let request = serde_json::from_slice(&body)
                    .map_err(|e| ApiError::invalid(format!("{} didn't understand the request: {}", M::NAME, explain(&e))))?;
                Ok(Json(handler(app, caller, request).await?).into_response())
            }
            .await;
            response.into_response()
        };
        self.router = self.router.route(&format!("/api/{}", M::NAME), post(route));
        self
    }

    /// Every RPC method registered on this router, with its scope and bot-scope policy.
    #[must_use]
    pub fn methods(&self) -> &[RouteMeta] {
        &self.methods
    }

    /// The finished routes.
    pub fn into_router(self) -> Router<App> {
        self.router.layer(DefaultBodyLimit::max(MAX_BODY))
    }
}
