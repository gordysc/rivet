//! Turns [`Method`]s into routes.

use std::future::Future;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, FromRequestParts, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use rivet_core::method::Scope;
use rivet_core::{ApiError, Method};

use crate::{App, Error, Result};

/// The largest request a method takes. Files have routes of their own.
const MAX_BODY: usize = 1024 * 1024;

/// Who's calling, worked out from a request's headers before its handler runs.
pub trait Caller: FromRequestParts<App, Rejection = Error> + Send + 'static {
    /// The methods this caller is right for. Giving a handler the wrong caller doesn't compile.
    const SCOPE: Scope;
}

/// Anyone at all: the caller of a [`Scope::Public`] method.
#[derive(Clone, Debug)]
pub struct Anyone {
    /// What their client calls itself. Nothing checks it.
    pub user_agent: String,
}

impl Caller for Anyone {
    const SCOPE: Scope = Scope::Public;
}

impl FromRequestParts<App> for Anyone {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _: &App) -> Result<Self> {
        let user_agent = parts.headers.get("user-agent").and_then(|v| v.to_str().ok()).unwrap_or_default();
        Ok(Self { user_agent: user_agent.chars().take(200).collect() })
    }
}

/// The API's routes, gathered one method at a time.
#[derive(Debug, Default)]
pub struct Rpc {
    router: Router<App>,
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
        let route = move |State(app): State<App>, caller: C, body: Bytes| async move {
            let response: Result<Response> = async {
                let request = serde_json::from_slice(&body)
                    .map_err(|e| ApiError::invalid(format!("{} didn't understand the request: {e}", M::NAME)))?;
                Ok(Json(handler(app, caller, request).await?).into_response())
            }
            .await;
            response.into_response()
        };
        self.router = self.router.route(&format!("/api/{}", M::NAME), post(route));
        self
    }

    /// The finished routes.
    pub fn into_router(self) -> Router<App> {
        self.router.layer(DefaultBodyLimit::max(MAX_BODY))
    }
}
