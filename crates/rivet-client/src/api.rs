//! Typed HTTP calls to a Rivet server.
//!
//! Every call sends only the headers its [`Scope`] asks for: public methods carry no credentials,
//! account methods carry the bearer token, and workspace methods carry both the token and
//! [`WORKSPACE_HEADER`].

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use rivet_core::account::Secret;
use rivet_core::method::{Scope, WORKSPACE_HEADER};
use rivet_core::{ApiError, EmojiId, ErrorCode, FileId, Method, WorkspaceId};
use url::{Host, Url};

/// How long to wait for a TCP/TLS connection to open.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default time to wait for a complete HTTP answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest error response body read from the server before falling back to a generic error (64 KiB).
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Largest JSON response body accepted from an API method call (16 MiB).
const MAX_API_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Sent in `User-Agent` so servers know which client is talking to them.
const USER_AGENT: &str = concat!("rivet-client/", env!("CARGO_PKG_VERSION"));

/// Why an [`Api`] couldn't be built for a server address.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The address isn't `https://` or `http://`, has no host, or contains credentials or a query.
    #[error("{0}")]
    InvalidServer(String),
    /// Plain `http://` was used for a host other than loopback, where tokens would travel in the clear.
    #[error("Use https:// for remote servers so your sign-in token stays private, or allow plain HTTP explicitly.")]
    InsecureUrl,
    /// The underlying HTTP client couldn't be created.
    #[error("Couldn't start the HTTP client: {0}")]
    Http(#[from] reqwest::Error),
}

/// A client for one Rivet server, optionally carrying a session token and a workspace.
///
/// Cheap to clone: clones share the connection pool, server address, and token.
///
/// # Examples
///
/// ```
/// use rivet_client::{Api, Url};
///
/// let url = Url::parse("https://chat.example.com").unwrap();
/// let api = Api::new(url).unwrap();
/// assert_eq!(api.server().as_str(), "https://chat.example.com/");
/// ```
#[derive(Clone)]
pub struct Api {
    /// Pooled HTTP client. `reqwest::Client` wraps an `Arc`, so cloning shares connections.
    http: reqwest::Client,
    /// Normalized server base address, wrapped in `Arc` so clones share one allocation.
    server: Arc<Url>,
    /// Optional bearer token, wrapped in `Arc` so clones share it without copying secret bytes.
    token: Option<Arc<Secret>>,
    /// Optional workspace sent in [`WORKSPACE_HEADER`] on workspace-scoped calls.
    workspace: Option<WorkspaceId>,
    /// Maximum time to wait for each HTTP call to finish.
    timeout: Duration,
}

// Custom `Debug` replaces the bearer token with a placeholder so logs never print secrets.
impl fmt::Debug for Api {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Api")
            .field("server", &self.server.as_str())
            // `as_ref()` borrows the `Option`'s inner value instead of moving it out of `self`.
            .field("token", &self.token.as_ref().map(|_| "Secret(…)"))
            .field("workspace", &self.workspace)
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// A process-local alias keeps independent event sequences separate across workspace switches.
#[must_use]
pub fn diagnostic_scope(workspace: WorkspaceId) -> u64 {
    use std::hash::{BuildHasher, RandomState};
    static KEY: std::sync::LazyLock<RandomState> = std::sync::LazyLock::new(RandomState::new);
    KEY.hash_one(workspace) >> 12
}

impl Api {
    /// Allocates a local operation number only for the temporary client and its proxy.
    #[must_use]
    pub fn diagnostic_trace(&self) -> Option<u64> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        static PORT: std::sync::LazyLock<Option<u16>> =
            std::sync::LazyLock::new(|| std::env::var("RIVET_DIAGNOSTICS_PORT").ok()?.parse().ok());
        let port = (*PORT)?;
        (self.server.host_str() == Some("127.0.0.1") && self.server.port_or_known_default() == Some(port))
            .then(|| NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// Checks and normalizes a server address without creating an HTTP client.
    ///
    /// # Errors
    ///
    /// Returns the same address errors as [`Self::new`], including plain HTTP outside loopback.
    pub fn server_address(server: Url) -> Result<Url, ClientError> {
        validate_server(server, false)
    }

    /// Connects to `server`. Plain `http://` is allowed only for loopback addresses (`localhost`,
    /// `127.0.0.0/8`, `::1`); use [`Api::new_insecure`] for plain HTTP on a private network.
    ///
    /// # Errors
    ///
    /// When `server` isn't a valid HTTP(S) base address, uses plain HTTP to a non-loopback host,
    /// or the HTTP client can't be initialized.
    pub fn new(server: Url) -> Result<Self, ClientError> {
        Self::build(server, false)
    }

    /// Connects to `server`, allowing plain `http://` even to non-loopback hosts.
    ///
    /// Only use this on a trusted private network or tunnel: bearer tokens sent over plain HTTP
    /// can be read in transit.
    ///
    /// # Errors
    ///
    /// When `server` isn't a valid HTTP(S) base address or the HTTP client can't be initialized.
    pub fn new_insecure(server: Url) -> Result<Self, ClientError> {
        Self::build(server, true)
    }

    /// Validates `server` and creates the pooled HTTP client.
    ///
    /// Allows plain `http://` to non-loopback hosts only when `allow_insecure` is `true`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when `server` fails validation or `reqwest` cannot initialize.
    fn build(server: Url, allow_insecure: bool) -> Result<Self, ClientError> {
        let server = validate_server(server, allow_insecure)?;
        // Reject redirects so bearer tokens are never forwarded to another host.
        // `?` converts `reqwest::Error` into `ClientError::Http` through `#[from]`.
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { http, server: Arc::new(server), token: None, workspace: None, timeout: REQUEST_TIMEOUT })
    }

    /// The server's normalized base address.
    #[must_use]
    pub fn server(&self) -> &Url {
        &self.server
    }

    /// The workspace sent with [`Scope::Workspace`] calls, if set.
    #[must_use]
    pub fn workspace(&self) -> Option<WorkspaceId> {
        self.workspace
    }

    /// Whether a session token is set.
    #[must_use]
    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    /// A copy that authenticates with `token`.
    #[must_use]
    pub fn with_token(&self, token: Secret) -> Self {
        // Struct update syntax (`..self.clone()`) reuses the other fields by bumping `Arc` counts.
        Self { token: Some(Arc::new(token)), ..self.clone() }
    }

    /// A copy with no session token.
    #[must_use]
    pub fn without_token(&self) -> Self {
        Self { token: None, ..self.clone() }
    }

    /// A copy that targets `workspace`.
    #[must_use]
    pub fn with_workspace(&self, workspace: WorkspaceId) -> Self {
        Self { workspace: Some(workspace), ..self.clone() }
    }

    /// A copy with no workspace set.
    #[must_use]
    pub fn without_workspace(&self) -> Self {
        Self { workspace: None, ..self.clone() }
    }

    /// A copy that waits at most `timeout` for each HTTP call.
    #[must_use]
    pub fn with_timeout(&self, timeout: Duration) -> Self {
        Self { timeout, ..self.clone() }
    }

    /// Calls one API method and decodes its JSON answer.
    ///
    /// The generic `M` selects the endpoint name, required auth scope, and decoded output type
    /// at compile time.
    ///
    /// # Errors
    ///
    /// Returns the server's [`ApiError`], or an [`ApiError`] with [`ErrorCode::Unreachable`] when
    /// the connection drops, times out, or returns something other than JSON. Calling an account
    /// or workspace method without the required token or workspace fails locally before sending.
    pub async fn call<M: Method>(&self, request: M) -> Result<M::Output, ApiError> {
        self.call_traced(request, self.diagnostic_trace()).await
    }

    /// Starts the request with the operation number allocated at desktop dispatch.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::call`].
    pub async fn call_traced<M: Method>(&self, request: M, trace: Option<u64>) -> Result<M::Output, ApiError> {
        let mut req = self.http.post(self.endpoint(&["api", M::NAME])).timeout(self.timeout).json(&request);
        match M::SCOPE {
            Scope::Public => {}
            Scope::Account => {
                // `as_deref()` turns `&Option<Arc<Secret>>` into `Option<&Secret>` without cloning.
                // `ok_or_else` takes a closure so the error is only allocated when `token` is `None`.
                let token = self.token.as_deref().ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Sign in first."))?;
                req = req.bearer_auth(token.expose());
            }
            Scope::Workspace => {
                let token = self.token.as_deref().ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Sign in first."))?;
                let workspace = self.workspace.ok_or_else(|| ApiError::invalid("Choose a workspace first."))?;
                req = req.bearer_auth(token.expose()).header(WORKSPACE_HEADER, workspace.to_string());
            }
        }

        if let Some(id) = trace {
            req = req.header("x-request-id", format!("rivet-diag-{id}"));
        }
        let scope = trace.and_then(|_| self.workspace.map(diagnostic_scope));
        tracing::debug!(method = M::NAME, trace, scope, "sending request");
        let start = std::time::Instant::now();
        // `map_err` translates `reqwest::Error` into `ApiError` before `?` returns early.
        let mut response = req.send().await.map_err(transport_error)?;
        let status = response.status();
        let lost = || ApiError::new(ErrorCode::Unreachable, "The connection to the server was lost before the answer arrived. Try again.");

        let result = if status.is_success() {
            // Keep body errors in the result so the trace also completes for interrupted downloads.
            read_bounded(
                &mut response,
                MAX_API_BODY_BYTES,
                ApiError::new(ErrorCode::Unreachable, "The server sent an answer larger than this app can read. Try again in a moment."),
                lost(),
            )
            .await
            .and_then(|body| {
                serde_json::from_slice(&body).map_err(|_| {
                    ApiError::new(
                        ErrorCode::Unreachable,
                        "The server sent an answer this app couldn't read. Check the server address and try again.",
                    )
                })
            })
        } else {
            let fallback =
                ApiError::new(ErrorCode::Unreachable, "The server sent an answer this app couldn't read. Try again in a moment.");
            let body = read_bounded(&mut response, MAX_ERROR_BODY_BYTES, fallback.clone(), fallback.clone()).await.unwrap_or_default();
            let error = serde_json::from_slice::<ApiError>(&body).unwrap_or(fallback);
            Err(error)
        };
        tracing::debug!(
            method = M::NAME,
            trace,
            status = status.as_u16(),
            failed = result.is_err(),
            elapsed_us = start.elapsed().as_micros() as u64,
            "received response"
        );
        result
    }

    /// Downloads one stored link-preview image from `path` (such as `/links/images/{id}`) using
    /// the current session token and workspace, capping the response at `max_bytes`.
    ///
    /// Rejects paths outside `/links/images/{id}`, redirects (already disabled on the shared
    /// client), HTML or SVG content types, and bodies (including error bodies) larger than their
    /// limits.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] when `path` is invalid, the caller is not signed in with an active
    /// workspace, the server rejects the request, the content type is disallowed, or the image
    /// exceeds `max_bytes`.
    pub async fn get_preview_image(&self, path: &str, max_bytes: usize) -> Result<Vec<u8>, ApiError> {
        let id = parse_preview_image_id(path).ok_or_else(|| ApiError::invalid("That preview image address isn't valid."))?;
        self.download_image(&["links", "images", id], max_bytes).await
    }

    /// Downloads a block image from the active workspace with the preview byte limit.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid paths, redirects, access failures, or unsupported images.
    pub async fn get_block_image(&self, path: &str, max_bytes: usize) -> Result<Vec<u8>, ApiError> {
        let segments = block_image_segments(path).ok_or_else(|| ApiError::invalid("Check the app image address."))?;
        self.download_image(&segments, max_bytes).await
    }

    /// Fetches a raster from a route whose segments the caller has checked.
    async fn download_image(&self, segments: &[&str], max_bytes: usize) -> Result<Vec<u8>, ApiError> {
        let token = self.token.as_deref().ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Sign in first."))?;
        let workspace = self.workspace.ok_or_else(|| ApiError::invalid("Choose a workspace first."))?;

        let mut response = self
            .http
            .get(self.endpoint(segments))
            .timeout(self.timeout)
            .bearer_auth(token.expose())
            .header(WORKSPACE_HEADER, workspace.to_string())
            .send()
            .await
            .map_err(transport_error)?;

        let status = response.status();
        if !status.is_success() {
            let fallback = ApiError::new(ErrorCode::Unreachable, "Couldn't load the preview image.");
            let error_limit = MAX_ERROR_BODY_BYTES.min(max_bytes);
            let body = read_bounded(&mut response, error_limit, fallback.clone(), fallback.clone()).await.unwrap_or_default();
            let error = serde_json::from_slice::<ApiError>(&body).unwrap_or(fallback);
            return Err(error);
        }

        if let Some(content_type) = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
            let mime = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            // Never accept active document formats, even if a server mislabels an image.
            if !mime.starts_with("image/") || mime == "image/svg+xml" {
                return Err(ApiError::invalid("The preview image has an unsupported file type."));
            }
        }

        read_bounded(
            &mut response,
            max_bytes,
            ApiError::invalid("The preview image is too large to display."),
            ApiError::new(ErrorCode::Unreachable, "The preview image stopped loading before it finished."),
        )
        .await
    }

    /// Downloads a workspace custom emoji image from `GET /emoji/{id}`, capping the response body
    /// at `max_bytes` so an oversized reply cannot exhaust memory.
    ///
    /// Sends the account bearer token and [`WORKSPACE_HEADER`], matching workspace-scoped RPCs.
    /// Rejects non-image or SVG content types and caps both image and error bodies.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] if credentials or workspace are missing, the network fails, the server
    /// answers with a non-success status, the content type is disallowed, or the response exceeds
    /// `max_bytes`.
    pub async fn download_emoji(&self, id: EmojiId, max_bytes: usize) -> Result<Vec<u8>, ApiError> {
        let token = self.token.as_deref().ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Sign in first."))?;
        let workspace = self.workspace.ok_or_else(|| ApiError::invalid("Choose a workspace first."))?;
        let id_str = id.to_string();
        let mut response = self
            .http
            .get(self.endpoint(&["emoji", &id_str]))
            .timeout(self.timeout)
            .bearer_auth(token.expose())
            .header(WORKSPACE_HEADER, workspace.to_string())
            .send()
            .await
            .map_err(transport_error)?;

        let status = response.status();
        if !status.is_success() {
            let fallback = ApiError::new(ErrorCode::Unreachable, "Couldn't load that custom emoji image. Try again in a moment.");
            let error_limit = MAX_ERROR_BODY_BYTES.min(max_bytes);
            let body = read_bounded(&mut response, error_limit, fallback.clone(), fallback.clone()).await.unwrap_or_default();
            let error = serde_json::from_slice::<ApiError>(&body).unwrap_or(fallback);
            return Err(error);
        }

        if let Some(content_type) = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
            let mime = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            // Never accept active document formats, even if a server mislabels an emoji image.
            if !mime.starts_with("image/") || mime == "image/svg+xml" {
                return Err(ApiError::invalid("That custom emoji image has an unsupported file type."));
            }
        }

        read_bounded(
            &mut response,
            max_bytes,
            ApiError::invalid("That custom emoji image is too large to load."),
            ApiError::new(ErrorCode::Unreachable, "The connection to the server was lost before the image finished loading."),
        )
        .await
    }

    /// Downloads up to `max_bytes` of a workspace file or its thumbnail into memory.
    ///
    /// When `range_end` is `Some(last)` (inclusive byte index), sends an HTTP `Range` header so
    /// large text files transfer only the requested prefix while still enforcing `max_bytes`
    /// client-side via `read_bounded`. Rejects redirects, SVG thumbnails, and oversized bodies.
    ///
    /// # Errors
    ///
    /// Returns [`ApiError`] when not signed in with an active workspace, when access is denied,
    /// when `thumbnail` returns a non-raster content type, or when the body exceeds `max_bytes`.
    pub async fn get_file_bytes(
        &self,
        id: FileId,
        thumbnail: bool,
        range_end: Option<usize>,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ApiError> {
        let token = self.token.as_deref().ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Sign in first."))?;
        let workspace = self.workspace.ok_or_else(|| ApiError::invalid("Choose a workspace first."))?;
        let id_str = id.to_string();
        let url = if thumbnail { self.endpoint(&["files", &id_str, "thumbnail"]) } else { self.endpoint(&["files", &id_str]) };

        let mut req = self.http.get(url).timeout(self.timeout).bearer_auth(token.expose()).header(WORKSPACE_HEADER, workspace.to_string());
        if let Some(last) = range_end {
            req = req.header(reqwest::header::RANGE, format!("bytes=0-{last}"));
        }

        let mut response = req.send().await.map_err(transport_error)?;
        let status = response.status();
        // A 416 response on a 0-byte file with a Range header simply means the file is empty.
        if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && range_end.is_some() {
            return Ok(Vec::new());
        }
        if !status.is_success() {
            let fallback = if status == reqwest::StatusCode::NOT_FOUND {
                ApiError::not_found("That file is no longer available.")
            } else if status == reqwest::StatusCode::FORBIDDEN {
                ApiError::forbidden("You can't open that file.")
            } else {
                ApiError::new(ErrorCode::Unreachable, "Couldn't load the file.")
            };
            let error_limit = MAX_ERROR_BODY_BYTES.min(max_bytes.max(1));
            let body = read_bounded(&mut response, error_limit, fallback.clone(), fallback.clone()).await.unwrap_or_default();
            let error = serde_json::from_slice::<ApiError>(&body).unwrap_or(fallback);
            return Err(error);
        }

        if thumbnail && let Some(content_type) = response.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
            let mime = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
            if !mime.starts_with("image/") || mime == "image/svg+xml" {
                return Err(ApiError::invalid("That preview has an unsupported file type."));
            }
        }

        read_bounded(
            &mut response,
            max_bytes,
            ApiError::invalid("That file is too large to preview here."),
            ApiError::new(ErrorCode::Unreachable, "The file stopped loading before it finished."),
        )
        .await
    }

    /// The underlying pooled HTTP client, for [`crate::upload`].
    pub(crate) fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// The token, for [`crate::gateway`] and [`crate::upload`].
    pub(crate) fn token(&self) -> Option<&Secret> {
        self.token.as_deref()
    }

    /// The WebSocket address for `/gateway`, matching the server's scheme (`http` -> `ws`, `https` -> `wss`).
    pub(crate) fn gateway_url(&self) -> Url {
        let mut url = self.endpoint(&["gateway"]);
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        // `set_scheme` only fails for non-HTTP schemes, which `validate_server` already rejects.
        let _ = url.set_scheme(scheme);
        url
    }

    /// Appends path segments to the normalized server base URL.
    pub(crate) fn endpoint(&self, segments: &[&str]) -> Url {
        // Dereference `Arc<Url>` so we clone the `Url` itself into an owned, mutable copy.
        let mut url = (*self.server).clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        url
    }
}

/// Checks that `server` is a clean HTTP(S) base address and strips any trailing slash.
///
/// Rejects plain `http://` for non-loopback hosts unless `allow_insecure` is `true`.
///
/// # Errors
///
/// Returns [`ClientError::InsecureUrl`] for disallowed plain HTTP, or
/// [`ClientError::InvalidServer`] for unsupported schemes, missing hosts, credentials, queries,
/// or fragments.
fn validate_server(mut server: Url, allow_insecure: bool) -> Result<Url, ClientError> {
    match server.scheme() {
        "https" => {}
        "http" => {
            if !allow_insecure && !is_loopback(&server) {
                return Err(ClientError::InsecureUrl);
            }
        }
        scheme => {
            return Err(ClientError::InvalidServer(format!("Server addresses must start with https:// or http://, not {scheme}://.")));
        }
    }
    if server.host().is_none() || server.cannot_be_a_base() {
        return Err(ClientError::InvalidServer("Give a full server address with a host name.".into()));
    }
    if !server.username().is_empty() || server.password().is_some() {
        return Err(ClientError::InvalidServer("Server addresses can't include a username or password.".into()));
    }
    if server.query().is_some() || server.fragment().is_some() {
        return Err(ClientError::InvalidServer("Server addresses can't include a query string or fragment.".into()));
    }
    // Strip trailing slashes so endpoint joining is consistent whether the caller included one or not.
    if let Ok(mut segments) = server.path_segments_mut() {
        segments.pop_if_empty();
    }
    Ok(server)
}

/// Returns `true` when `url` points to localhost or a loopback IP address (`127.0.0.0/8`, `::1`).
fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost") || host.to_ascii_lowercase().ends_with(".localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Turns a network-level `reqwest::Error` into a user-facing [`ErrorCode::Unreachable`] error.
pub(crate) fn transport_error(error: reqwest::Error) -> ApiError {
    if error.is_timeout() {
        ApiError::new(ErrorCode::Unreachable, "The server took too long to answer. Try again.")
    } else if error.is_connect() {
        ApiError::new(ErrorCode::Unreachable, "Couldn't reach the server. Check your connection and try again.")
    } else {
        ApiError::new(ErrorCode::Unreachable, "The connection to the server was lost. Try again.")
    }
}

/// Reads a response body chunk by chunk up to `max_bytes`, failing immediately without buffering
/// past the limit when `Content-Length` or the streamed body exceeds `max_bytes`.
pub(crate) async fn read_bounded(
    response: &mut reqwest::Response,
    max_bytes: usize,
    too_large: ApiError,
    lost: ApiError,
) -> Result<Vec<u8>, ApiError> {
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        return Err(too_large);
    }
    // Cap initial pre-allocation so an exaggerated `Content-Length` cannot force a huge upfront buffer.
    let initial =
        response.content_length().and_then(|len| usize::try_from(len).ok()).map_or(0, |len| len.min(max_bytes).min(MAX_ERROR_BODY_BYTES));
    let mut bytes = Vec::with_capacity(initial);
    while let Some(chunk) = response.chunk().await.map_err(|_| lost.clone())? {
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(too_large);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Extracts the single image ID segment from a server-relative preview image path.
///
/// Only paths of the form `/links/images/{id}` with a single safe path segment are accepted, so
/// credentials are never sent to arbitrary URLs or traversed paths.
fn parse_preview_image_id(path: &str) -> Option<&str> {
    let id = path.strip_prefix("/links/images/")?;
    if id.is_empty() || id == "." || id == ".." || id.contains(['/', '\\', '?', '#']) || id.chars().any(char::is_control) {
        return None;
    }
    Some(id)
}

/// Accepts only the two server routes that serve app images.
fn block_image_segments(path: &str) -> Option<Vec<&str>> {
    let (base, id) = path.rsplit_once('/')?;
    let uuid = uuid::Uuid::parse_str(id).ok()?;
    if uuid.to_string() != id {
        return None;
    }
    match base {
        "/apps/images" => Some(vec!["apps", "images", id]),
        "/files" => Some(vec!["files", id]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for URL validation, header scoping, and transport errors.

    use super::*;

    /// Checks loopback plain-HTTP rules and invalid URL rejections.
    #[test]
    fn plain_http_is_allowed_only_for_loopback_unless_explicit() {
        for ok in [
            "https://chat.example.com",
            "https://chat.example.com/rivet/",
            "http://localhost:7400",
            "http://app.localhost:7400",
            "http://127.0.0.1:7400",
            "http://[::1]:7400",
        ] {
            assert!(Api::new(Url::parse(ok).unwrap()).is_ok(), "{ok} should be allowed");
        }
        assert!(matches!(Api::new(Url::parse("http://chat.example.com").unwrap()), Err(ClientError::InsecureUrl)));
        assert!(Api::new_insecure(Url::parse("http://chat.example.com").unwrap()).is_ok());
        assert!(matches!(Api::new(Url::parse("ftp://chat.example.com").unwrap()), Err(ClientError::InvalidServer(_))));
        assert!(matches!(Api::new(Url::parse("https://u:p@chat.example.com").unwrap()), Err(ClientError::InvalidServer(_))));
        assert!(matches!(Api::new(Url::parse("https://chat.example.com?a=1").unwrap()), Err(ClientError::InvalidServer(_))));
    }

    /// Confirms the custom `Debug` output redacts the bearer token.
    #[test]
    fn debug_never_reveals_the_token() {
        let api = Api::new(Url::parse("https://chat.example.com").unwrap())
            .unwrap()
            .with_token(Secret::new("rvs_super_secret_token"))
            .with_workspace(WorkspaceId::new());
        let shown = format!("{api:?}");
        assert!(!shown.contains("rvs_super_secret_token"));
        assert!(shown.contains("Secret"));
    }

    /// Confirms base path segments stay intact and HTTP schemes switch to WebSocket schemes.
    #[test]
    fn endpoints_preserve_base_path_and_switch_ws_scheme() {
        let tls = Api::new(Url::parse("https://chat.example.com/rivet/").unwrap()).unwrap();
        assert_eq!(tls.endpoint(&["api", "channels.create"]).as_str(), "https://chat.example.com/rivet/api/channels.create");
        assert_eq!(tls.gateway_url().as_str(), "wss://chat.example.com/rivet/gateway");

        let local = Api::new(Url::parse("http://127.0.0.1:7400").unwrap()).unwrap();
        assert_eq!(local.endpoint(&["api", "workspaces.boot"]).as_str(), "http://127.0.0.1:7400/api/workspaces.boot");
        assert_eq!(local.gateway_url().as_str(), "ws://127.0.0.1:7400/gateway");
    }

    /// Checks local auth checks, public header omission, bad bodies, and timeouts.
    #[tokio::test]
    async fn scope_headers_and_transport_errors() {
        use rivet_core::account::{Me, SignIn};
        use rivet_core::workspace::Boot;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        // Missing credentials fail locally without talking to the network.
        let base = Api::new(Url::parse("http://127.0.0.1:1").unwrap()).unwrap();
        assert_eq!(base.call(Me {}).await.unwrap_err().code, ErrorCode::Unauthenticated);
        assert_eq!(base.with_token(Secret::new("tok")).call(Boot {}).await.unwrap_err().code, ErrorCode::Invalid);

        // Public call never sends Authorization or rivet-workspace even when set on Api.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let raw = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            assert!(!raw.contains("authorization:"), "public method leaked authorization: {raw}");
            assert!(!raw.contains("rivet-workspace:"), "public method leaked workspace: {raw}");
            // Reply with non-JSON 200 to verify Unreachable mapping.
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\n<html></html>").await.unwrap();
        });
        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap())
            .unwrap()
            .with_token(Secret::new("rvs_secret"))
            .with_workspace(WorkspaceId::new());
        let err = api.call(SignIn { email: "ada@example.com".into(), password: Secret::new("correct horse") }).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
        server.await.unwrap();

        // Non-JSON 502 becomes Unreachable.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            sock.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 11\r\n\r\nBad Gateway").await.unwrap();
        });
        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap()).unwrap().with_token(Secret::new("tok"));
        assert_eq!(api.call(Me {}).await.unwrap_err().code, ErrorCode::Unreachable);
        server.await.unwrap();

        // Timeout becomes Unreachable.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _hang = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap())
            .unwrap()
            .with_token(Secret::new("tok"))
            .with_timeout(Duration::from_millis(80));
        assert_eq!(api.call(Me {}).await.unwrap_err().code, ErrorCode::Unreachable);
    }

    /// Refuses alternate hosts and extra segments before adding credentials.
    #[test]
    fn block_image_routes() {
        let id = uuid::Uuid::nil();
        for root in ["/apps/images", "/files"] {
            assert!(block_image_segments(&format!("{root}/{id}")).is_some());
            for prefix in ["https://example.com", "//example.com", "/.."] {
                assert!(block_image_segments(&format!("{prefix}{root}/{id}")).is_none());
            }
            assert!(block_image_segments(&format!("{root}/{id}?next")).is_none());
        }
    }

    /// Checks that preview image paths only accept single segments under `/links/images/`.
    #[test]
    fn preview_image_path_validation() {
        assert_eq!(
            parse_preview_image_id("/links/images/0197a5f0-0000-7000-8000-000000000001"),
            Some("0197a5f0-0000-7000-8000-000000000001")
        );
        for bad in [
            "",
            "/links/images/",
            "/links/images/..",
            "/links/images/a/b",
            "/links/images/a?b=1",
            "/links/images/a#frag",
            "https://evil.example/links/images/1",
            "/files/1",
        ] {
            assert_eq!(parse_preview_image_id(bad), None, "expected rejection for {bad}");
        }
    }

    /// Receives the JSON log for one test on its local runtime thread.
    #[derive(Clone, Default)]
    struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogBuffer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A failure after the headers still completes the original operation exactly once.
    #[tokio::test]
    async fn failed_download_keeps_its_completion_record() {
        use rivet_core::account::Me;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let log = LogBuffer::default();
        let writer = log.clone();
        let subscriber =
            tracing_subscriber::fmt().json().with_max_level(tracing::Level::DEBUG).with_writer(move || writer.clone()).finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for length in [MAX_API_BODY_BYTES + 1, 8] {
                let (mut socket, _) = listener.accept().await.unwrap();
                assert!(socket.read(&mut [0; 4096]).await.unwrap() > 0);
                // Close with no body to exercise both the header limit and an interrupted read.
                let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
                socket.write_all(headers.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });
        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap()).unwrap().with_token(Secret::new("tok"));
        for trace in [11, 12] {
            assert_eq!(api.call_traced(Me {}, Some(trace)).await.unwrap_err().code, ErrorCode::Unreachable);
        }
        server.await.unwrap();
        let bytes = log.0.lock().unwrap();
        let answers: Vec<_> = serde_json::Deserializer::from_slice(&bytes)
            .into_iter::<serde_json::Value>()
            .map(|entry| entry.unwrap()["fields"].take())
            .filter(|fields| fields["message"] == "received response")
            .collect();
        assert_eq!(answers.len(), 2);
        for (answer, trace) in answers.iter().zip([11, 12]) {
            assert_eq!(answer["trace"], trace);
            assert_eq!(answer["status"], 200);
            assert!(answer["elapsed_us"].is_u64());
            assert_eq!(answer["failed"], true);
        }
    }

    /// Checks that oversized error bodies on both `get_preview_image` and `call` are aborted
    /// instead of buffered into memory (both with `Content-Length` and chunked/unbounded streams).
    #[tokio::test]
    async fn oversized_error_bodies_are_capped() {
        use rivet_core::account::Me;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio::net::TcpListener;

        // 1. `get_preview_image` with a 500 error whose Content-Length exceeds `max_bytes`.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            // Advertise a 10 MiB error body and never send it; client must reject from headers.
            let _ = sock.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 10485760\r\n\r\n").await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap())
            .unwrap()
            .with_token(Secret::new("tok"))
            .with_workspace(WorkspaceId::new())
            .with_timeout(Duration::from_secs(2));
        let err = api.get_preview_image("/links/images/img1", 1024).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
        server.abort();

        // 2. `get_preview_image` with a streaming 502 error body (no Content-Length) that exceeds `max_bytes`.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n").await;
            let chunk = vec![b'x'; 2048];
            let _ = sock.write_all(&chunk).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap())
            .unwrap()
            .with_token(Secret::new("tok"))
            .with_workspace(WorkspaceId::new())
            .with_timeout(Duration::from_secs(2));
        let err = api.get_preview_image("/links/images/img2", 512).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
        server.abort();

        // 3. `Api::call` with an oversized error body also stops immediately without timing out.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 10485760\r\n\r\n").await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap())
            .unwrap()
            .with_token(Secret::new("tok"))
            .with_timeout(Duration::from_secs(2));
        let err = api.call(Me {}).await.unwrap_err();
        assert_eq!(err.code, ErrorCode::Unreachable);
        server.abort();
    }
}
