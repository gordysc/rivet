//! Safe outbound HTTP/1.1 + rustls fetcher for external link previews and their images.
//!
//! Every hop validates the URL, resolves DNS itself, refuses if any resolved address is non-public,
//! connects straight to a checked socket address (ignoring all proxy environment variables), caps
//! headers, timeouts, and decompressed body bytes, and sends no cookies or referrer.

use std::collections::HashMap;
use std::io::{self, Cursor, Write as _};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use axum::body::Bytes;
use flate2::write::{GzDecoder, ZlibDecoder};
use http::header::{
    ACCEPT, ACCEPT_ENCODING, CONNECTION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderName, HeaderValue, LOCATION,
    RETRY_AFTER, USER_AGENT,
};
use http::{HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use image::codecs::jpeg::JpegEncoder;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use rivet_core::WorkspaceId;
use rivet_core::links::MAX_URL_LEN;
use rustls::RootCertStore;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{self, JoinHandle};
use tokio::time;
use tokio_rustls::TlsConnector;
use url::{Host, Url};

use crate::links::addr::is_allowed_target;

/// Maximum number of HTTP redirects followed by hand before refusing a fetch.
pub(crate) const MAX_REDIRECTS: usize = 3;

/// Generic user agent identifying only the product.
pub(crate) const PRODUCT_USER_AGENT: &str = "Rivet";

/// Maximum number of HTTP response headers accepted on one hop.
const MAX_HEADER_COUNT: usize = 64;

/// Maximum decoded pixel dimension accepted for a remote preview image.
const MAX_IMAGE_SIDE: u32 = 4_096;

/// Maximum decoded pixel buffer allocation (64 MiB) for a remote preview image.
const MAX_IMAGE_DECODE_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum width or height of a stored preview image, in pixels.
const PREVIEW_IMAGE_MAX_SIDE: u32 = 720;

/// Failure categories for an outbound fetch. Never carries raw URLs or page text so logs stay safe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FetchFailure {
    /// URL failed scheme, credential, length, or port validation.
    InvalidUrl,
    /// DNS returned no records or failed to resolve.
    DnsFailed,
    /// At least one resolved address failed the public-address (or test loopback) check.
    DisallowedAddress,
    /// More than [`MAX_REDIRECTS`] hops were requested, or a redirect `Location` was missing/bad.
    RedirectFailed,
    /// Connecting, TLS handshake, or reading the response exceeded its time limit.
    TimedOut,
    /// HTTP status was neither 2xx nor a supported redirect.
    HttpStatus,
    /// Response headers exceeded the configured byte limit or header count.
    HeadersTooLarge,
    /// Response `Content-Type` was not allowed for this fetch kind.
    UnsupportedContentType,
    /// Response `Content-Encoding` was unsupported or failed decompression.
    InvalidEncoding,
    /// Response body (compressed or after decompression) exceeded the byte limit.
    BodyTooLarge,
    /// Underlying TCP, TLS, or HTTP transport error.
    Transport,
}

impl FetchFailure {
    /// Short static label safe to emit in structured logs.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidUrl => "invalid_url",
            Self::DnsFailed => "dns_failed",
            Self::DisallowedAddress => "disallowed_address",
            Self::RedirectFailed => "redirect_failed",
            Self::TimedOut => "timed_out",
            Self::HttpStatus => "http_status",
            Self::HeadersTooLarge => "headers_too_large",
            Self::UnsupportedContentType => "unsupported_content_type",
            Self::InvalidEncoding => "invalid_encoding",
            Self::BodyTooLarge => "body_too_large",
            Self::Transport => "transport",
        }
    }
}

/// Parameters controlling how one safe HTTP fetch behaves.
#[derive(Clone, Debug)]
pub(crate) struct FetchConfig {
    /// Time limit for establishing one TCP/TLS connection.
    pub connect_timeout: Duration,
    /// Total time limit across all DNS lookups, redirects, headers, and body reads.
    pub total_timeout: Duration,
    /// Maximum total bytes of HTTP response headers accepted per hop.
    pub max_header_bytes: usize,
    /// Maximum HTML page size in bytes after decompression.
    pub max_html_bytes: usize,
    /// Maximum preview image download size in bytes after decompression.
    pub max_image_bytes: usize,
    /// Explicit loopback `(ip, port)` targets permitted for tests only; always empty in production.
    pub allowed_loopback_targets: Vec<SocketAddr>,
}

/// What kind of resource a fetch expects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchKind {
    /// An HTML page (`text/html` or `application/xhtml+xml`).
    Html,
    /// A raster image whose magic bytes will still be verified with `infer`.
    Image,
}

/// Completed safe HTTP response payload and final URL after redirects.
#[derive(Debug)]
pub(crate) struct FetchedResponse {
    /// Final URL after following up to [`MAX_REDIRECTS`] redirects (used to resolve relative images).
    pub final_url: Url,
    /// Decompressed response bytes, guaranteed within the configured byte limit.
    pub body: Vec<u8>,
}

/// Parameters controlling how one safe outbound HTTPS `POST` JSON request behaves.
#[derive(Clone, Debug)]
pub(crate) struct PostConfig {
    /// Time limit for one DNS lookup, TCP connect, or TLS handshake.
    pub connect_timeout: Duration,
    /// Total time limit across DNS lookups, redirects, headers, and response body reads.
    pub total_timeout: Duration,
    /// Maximum total bytes of HTTP response headers accepted per hop.
    pub max_header_bytes: usize,
    /// Maximum response body bytes read into memory.
    pub max_response_bytes: usize,
    /// When `true`, responses larger than `max_response_bytes` fail with [`FetchFailure::BodyTooLarge`].
    /// When `false`, reading stops cleanly once `max_response_bytes` have been read.
    pub fail_on_large_body: bool,
    /// Explicit loopback `(ip, port)` targets permitted for tests/dev only; always empty in production.
    pub allowed_loopback_targets: Vec<SocketAddr>,
}

/// Completed safe HTTP `POST` response with status, optional `Retry-After` header, and bounded body.
#[derive(Debug)]
pub(crate) struct PostResponse {
    /// HTTP status code returned by the receiver.
    pub status: StatusCode,
    /// Raw `Retry-After` header value, if the receiver sent one.
    pub retry_after: Option<String>,
    /// Bounded response body bytes.
    pub body: Vec<u8>,
}

/// Re-encoded raster preview image ready to write into object storage.
#[derive(Debug)]
pub(crate) struct ProcessedImage {
    /// Stored image width in pixels.
    pub width: i32,
    /// Stored image height in pixels.
    pub height: i32,
    /// Encoded PNG or JPEG bytes.
    pub bytes: Bytes,
    /// Guaranteed safe MIME type (`"image/png"` or `"image/jpeg"`).
    pub media_type: &'static str,
}

/// Builds the shared rustls [`TlsConnector`] using bundled Mozilla root certificates and HTTP/1.1 ALPN.
///
/// Explicitly selects the `aws_lc_rs` crypto provider so initialization never depends on
/// process-global rustls defaults.
#[must_use]
pub(crate) fn build_tls_connector() -> TlsConnector {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("rustls safe default protocol versions are always supported by aws-lc-rs")
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Request HTTP/1.1 explicitly so servers do not negotiate HTTP/2 over our HTTP/1.1 connection.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    TlsConnector::from(Arc::new(config))
}

/// Caps simultaneous outbound fetches across the whole server and per workspace.
#[derive(Debug)]
pub(crate) struct FetchLimiter {
    /// Server-wide concurrency cap.
    global: Arc<Semaphore>,
    /// Per-workspace concurrency cap.
    per_workspace_limit: usize,
    /// Active per-workspace semaphores held as `Weak` references so idle workspaces take no memory.
    workspaces: Mutex<HashMap<WorkspaceId, Weak<Semaphore>>>,
}

/// Held concurrency permits for one outbound fetch; automatically released on drop.
#[derive(Debug)]
pub(crate) struct FetchPermit {
    /// Held global permit (dropped first).
    _global: OwnedSemaphorePermit,
    /// Held workspace permit (dropped second).
    _workspace: OwnedSemaphorePermit,
}

impl FetchLimiter {
    /// Creates a new limiter with `global_limit` total slots and `per_workspace_limit` slots per workspace.
    #[must_use]
    pub(crate) fn new(global_limit: usize, per_workspace_limit: usize) -> Self {
        Self {
            global: Arc::new(Semaphore::new(global_limit.max(1))),
            per_workspace_limit: per_workspace_limit.max(1),
            workspaces: Mutex::new(HashMap::new()),
        }
    }

    /// Takes a fetch slot for `workspace`, or returns `None` when the workspace or the server has none
    /// free. It never waits, so a claimed job's lease can't run out in a queue.
    pub(crate) fn try_acquire(&self, workspace: WorkspaceId) -> Option<FetchPermit> {
        let workspace_slots = self.workspace_semaphore(workspace);
        let workspace_permit = workspace_slots.try_acquire_owned().ok()?;
        let global_permit = Arc::clone(&self.global).try_acquire_owned().ok()?;
        Some(FetchPermit { _global: global_permit, _workspace: workspace_permit })
    }

    /// How many more fetches this server may start now.
    pub(crate) fn free(&self) -> usize {
        self.global.available_permits()
    }

    /// Workspaces that use all of their fetch slots now.
    pub(crate) fn full_workspaces(&self) -> Vec<WorkspaceId> {
        let guard = self.workspaces.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let full = |weak: &Weak<Semaphore>| weak.upgrade().is_some_and(|slots| slots.available_permits() == 0);
        guard.iter().filter(|(_, weak)| full(weak)).map(|(&workspace, _)| workspace).collect()
    }

    /// Returns an existing live semaphore for `workspace` or creates a fresh one, pruning dead entries.
    fn workspace_semaphore(&self, workspace: WorkspaceId) -> Arc<Semaphore> {
        let mut guard = self.workspaces.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = guard.get(&workspace).and_then(Weak::upgrade) {
            return existing;
        }
        let sem = Arc::new(Semaphore::new(self.per_workspace_limit));
        guard.insert(workspace, Arc::downgrade(&sem));
        sem
    }
}

/// Fetches an HTML page safely under `config`, enforcing all SSRF, redirect, header, timeout,
/// content-type, and post-decompression body limits.
pub(crate) async fn fetch_html(raw_url: &str, tls: &TlsConnector, config: &FetchConfig) -> Result<FetchedResponse, FetchFailure> {
    fetch_resource(raw_url, FetchKind::Html, config.max_html_bytes, tls, config).await
}

/// Fetches a preview image safely under `config`, sniffs its magic bytes, and re-encodes it into a
/// bounded JPEG or PNG on a blocking thread. Never accepts SVG or HTML.
pub(crate) async fn fetch_image(raw_url: &str, tls: &TlsConnector, config: &FetchConfig) -> Result<ProcessedImage, FetchFailure> {
    let response = fetch_resource(raw_url, FetchKind::Image, config.max_image_bytes, tls, config).await?;
    let body = response.body;
    task::spawn_blocking(move || process_preview_image(&body))
        .await
        .map_err(|_| FetchFailure::Transport)?
        .ok_or(FetchFailure::UnsupportedContentType)
}

/// Validates an outbound HTTPS callback URL.
///
/// Production requires `https://` on default port 443. Plain `http://` (and custom loopback ports)
/// are permitted only when explicitly listed in `allowed_loopback_targets` for tests or local
/// development, and every resolved IP is still verified against [`is_allowed_target`].
pub(crate) fn validate_https_url(raw: &str, allowed_loopback_targets: &[SocketAddr]) -> Result<Url, FetchFailure> {
    if raw.is_empty() || raw.len() > MAX_URL_LEN || raw.chars().any(char::is_control) {
        return Err(FetchFailure::InvalidUrl);
    }
    let mut url = Url::parse(raw).map_err(|_| FetchFailure::InvalidUrl)?;
    if !url.username().is_empty() || url.password().is_some() || url.host().is_none() || url.cannot_be_a_base() {
        return Err(FetchFailure::InvalidUrl);
    }
    match url.scheme() {
        "https" => {
            if let Some(port) = url.port()
                && port != 443
                && !allowed_loopback_targets.iter().any(|t| t.port() == port)
            {
                return Err(FetchFailure::InvalidUrl);
            }
        }
        "http" => {
            let Some(port) = url.port() else {
                return Err(FetchFailure::InvalidUrl);
            };
            if !allowed_loopback_targets.iter().any(|t| t.port() == port) {
                return Err(FetchFailure::InvalidUrl);
            }
        }
        _ => return Err(FetchFailure::InvalidUrl),
    }
    url.set_fragment(None);
    Ok(url)
}

/// Sends a safe HTTP/1.1 `POST` with a JSON body and custom headers using the same DNS pinning,
/// public-IP verification, TLS configuration, header caps, and timeouts as link preview fetches.
///
/// Enforces HTTPS in production (with the same loopback allowlist exception for tests), refuses
/// redirects to any other host, scheme, or port, refuses non-`307`/`308` redirects on `POST`, and
/// caps response headers and body bytes.
pub(crate) async fn post_json(
    raw_url: &str,
    body: Bytes,
    extra_headers: &[(HeaderName, HeaderValue)],
    tls: &TlsConnector,
    config: &PostConfig,
) -> Result<PostResponse, FetchFailure> {
    let initial = validate_https_url(raw_url, &config.allowed_loopback_targets)?;
    time::timeout(config.total_timeout, post_json_loop(initial, body, extra_headers, tls, config))
        .await
        .map_err(|_| FetchFailure::TimedOut)?
}

/// Runs the bounded same-origin redirect loop for [`post_json`] inside the outer total timeout.
async fn post_json_loop(
    mut current: Url,
    body: Bytes,
    extra_headers: &[(HeaderName, HeaderValue)],
    tls: &TlsConnector,
    config: &PostConfig,
) -> Result<PostResponse, FetchFailure> {
    let initial_origin = origin_key(&current)?;
    for hop in 0..=MAX_REDIRECTS {
        let checked = resolve_and_check_target(&current, config.connect_timeout, &config.allowed_loopback_targets).await?;
        let request = build_post_request(&current, body.clone(), extra_headers)?;
        let response = send_one_hop_request(&current, &checked, request, tls, config.connect_timeout, config.max_header_bytes).await?;
        let status = response.status();
        check_header_size(response.headers(), config.max_header_bytes)?;

        if is_redirect(status) {
            // Only 307 and 308 preserve POST and its signed body; 301/302/303 are refused.
            if hop == MAX_REDIRECTS || !matches!(status, StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT) {
                return Err(FetchFailure::RedirectFailed);
            }
            let loc = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or(FetchFailure::RedirectFailed)?;
            let next = current.join(loc).map_err(|_| FetchFailure::RedirectFailed)?;
            let next = validate_https_url(next.as_str(), &config.allowed_loopback_targets)?;
            // Never follow a redirect to another host, scheme, or port.
            if origin_key(&next)? != initial_origin {
                return Err(FetchFailure::RedirectFailed);
            }
            current = next;
            continue;
        }

        let retry_after = response.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_owned());
        let body = read_raw_bounded_body(response.into_body(), config.max_response_bytes, config.fail_on_large_body).await?;
        return Ok(PostResponse { status, retry_after, body });
    }
    Err(FetchFailure::RedirectFailed)
}

/// Extracts `(scheme, lowercased host, effective port)` to enforce same-host redirects.
fn origin_key(url: &Url) -> Result<(String, String, u16), FetchFailure> {
    let host = url.host_str().ok_or(FetchFailure::InvalidUrl)?.to_ascii_lowercase();
    let port = url.port_or_known_default().ok_or(FetchFailure::InvalidUrl)?;
    Ok((url.scheme().to_owned(), host, port))
}

/// Validates, resolves, connects, follows up to [`MAX_REDIRECTS`] redirects by hand, and reads a
/// bounded response within `config.total_timeout`.
async fn fetch_resource(
    raw_url: &str,
    kind: FetchKind,
    max_body_bytes: usize,
    tls: &TlsConnector,
    config: &FetchConfig,
) -> Result<FetchedResponse, FetchFailure> {
    let initial = validate_url(raw_url, &config.allowed_loopback_targets)?;
    time::timeout(config.total_timeout, fetch_loop(initial, kind, max_body_bytes, tls, config)).await.map_err(|_| FetchFailure::TimedOut)?
}

/// Runs the manual redirect loop inside the outer total timeout.
async fn fetch_loop(
    mut current: Url,
    kind: FetchKind,
    max_body_bytes: usize,
    tls: &TlsConnector,
    config: &FetchConfig,
) -> Result<FetchedResponse, FetchFailure> {
    for hop in 0..=MAX_REDIRECTS {
        let checked = resolve_and_check(&current, config).await?;
        let response = send_one_hop(&current, &checked, kind, tls, config).await?;
        let status = response.status();
        check_header_size(response.headers(), config.max_header_bytes)?;

        if is_redirect(status) {
            if hop == MAX_REDIRECTS {
                return Err(FetchFailure::RedirectFailed);
            }
            let loc = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or(FetchFailure::RedirectFailed)?;
            let next = current.join(loc).map_err(|_| FetchFailure::RedirectFailed)?;
            current = validate_url(next.as_str(), &config.allowed_loopback_targets)?;
            continue;
        }

        if !status.is_success() {
            return Err(FetchFailure::HttpStatus);
        }

        check_content_type(response.headers(), kind)?;
        let encoding = parse_content_encoding(response.headers())?;
        if encoding == ContentEncoding::Identity
            && let Some(len) =
                response.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<u64>().ok())
            && len > max_body_bytes as u64
        {
            return Err(FetchFailure::BodyTooLarge);
        }

        let body = read_bounded_body(response.into_body(), encoding, max_body_bytes).await?;
        return Ok(FetchedResponse { final_url: current, body });
    }
    Err(FetchFailure::RedirectFailed)
}

/// Validates `raw` for scheme (`http`/`https` only), length, absence of credentials, host, and
/// default port (unless an explicit test loopback allowlist permits that port).
pub(crate) fn validate_url(raw: &str, allowed_loopback_targets: &[SocketAddr]) -> Result<Url, FetchFailure> {
    if raw.is_empty() || raw.len() > MAX_URL_LEN || raw.chars().any(char::is_control) {
        return Err(FetchFailure::InvalidUrl);
    }
    let mut url = Url::parse(raw).map_err(|_| FetchFailure::InvalidUrl)?;
    let default_port = match url.scheme() {
        "http" => 80,
        "https" => 443,
        _ => return Err(FetchFailure::InvalidUrl),
    };
    if !url.username().is_empty() || url.password().is_some() {
        return Err(FetchFailure::InvalidUrl);
    }
    if url.host().is_none() || url.cannot_be_a_base() {
        return Err(FetchFailure::InvalidUrl);
    }
    // `url.port()` is `None` for explicit default ports (`:80` on http, `:443` on https).
    if let Some(port) = url.port()
        && port != default_port
        && !allowed_loopback_targets.iter().any(|t| t.port() == port)
    {
        return Err(FetchFailure::InvalidUrl);
    }
    // Fragments are never sent over HTTP.
    url.set_fragment(None);
    Ok(url)
}

/// Resolves `url`'s host ourselves and refuses if DNS returns nothing or **any** resolved address
/// fails [`is_allowed_target`].
async fn resolve_and_check(url: &Url, config: &FetchConfig) -> Result<Vec<SocketAddr>, FetchFailure> {
    resolve_and_check_target(url, config.connect_timeout, &config.allowed_loopback_targets).await
}

/// Resolves `url`'s host directly and checks every resolved address against [`is_allowed_target`].
async fn resolve_and_check_target(
    url: &Url,
    connect_timeout: Duration,
    allowed_loopback_targets: &[SocketAddr],
) -> Result<Vec<SocketAddr>, FetchFailure> {
    let port = url.port_or_known_default().ok_or(FetchFailure::InvalidUrl)?;
    let addrs: Vec<SocketAddr> = match url.host() {
        Some(Host::Ipv4(v4)) => vec![SocketAddr::new(v4.into(), port)],
        Some(Host::Ipv6(v6)) => vec![SocketAddr::new(v6.into(), port)],
        Some(Host::Domain(domain)) => {
            if domain.is_empty() || domain.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
                return Err(FetchFailure::InvalidUrl);
            }
            let resolved = time::timeout(connect_timeout, lookup_host((domain, port)))
                .await
                .map_err(|_| FetchFailure::TimedOut)?
                .map_err(|_| FetchFailure::DnsFailed)?;
            resolved.collect()
        }
        None => return Err(FetchFailure::InvalidUrl),
    };
    if addrs.is_empty() {
        return Err(FetchFailure::DnsFailed);
    }
    // Every single resolved address must pass; a dual-homed or split-horizon record containing any
    // non-public address is refused outright.
    if addrs.iter().any(|&addr| !is_allowed_target(addr, url.scheme(), allowed_loopback_targets)) {
        return Err(FetchFailure::DisallowedAddress);
    }
    Ok(addrs)
}

/// Aborts the background HTTP/1.1 connection driver when dropped so timed-out or cancelled fetches
/// close their socket immediately.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Holds a hyper response together with its connection task drop guard so the connection stays
/// alive while the body streams and aborts as soon as the response drops.
struct LiveResponse {
    /// Incoming HTTP response from `hyper`.
    inner: http::Response<Incoming>,
    /// Connection driver task aborted automatically when `LiveResponse` drops.
    _conn: AbortOnDrop,
}

impl LiveResponse {
    /// HTTP status code of the response.
    fn status(&self) -> StatusCode {
        self.inner.status()
    }

    /// HTTP headers of the response.
    fn headers(&self) -> &HeaderMap {
        self.inner.headers()
    }

    /// Consumes this wrapper and returns the body paired with its connection guard.
    fn into_body(self) -> (Incoming, AbortOnDrop) {
        (self.inner.into_body(), self._conn)
    }
}

/// Connects directly to one of the already-checked `addrs`, wraps TLS for `https`, and sends one
/// HTTP/1.1 `GET` request with no cookies, no referrer, and a generic product user agent.
async fn send_one_hop(
    url: &Url,
    addrs: &[SocketAddr],
    kind: FetchKind,
    tls: &TlsConnector,
    config: &FetchConfig,
) -> Result<LiveResponse, FetchFailure> {
    let request = build_request(url, kind)?;
    send_one_hop_request(url, addrs, request, tls, config.connect_timeout, config.max_header_bytes).await
}

/// Connects directly to one of the already-checked `addrs`, wraps TLS for `https`, and sends one
/// HTTP/1.1 request over the checked connection.
async fn send_one_hop_request<B>(
    url: &Url,
    addrs: &[SocketAddr],
    request: Request<B>,
    tls: &TlsConnector,
    connect_timeout: Duration,
    max_header_bytes: usize,
) -> Result<LiveResponse, FetchFailure>
where
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let tcp = connect_checked(addrs, connect_timeout).await?;

    if url.scheme() == "https" {
        let server_name = server_name_for(url)?;
        let tls_stream = time::timeout(connect_timeout, tls.connect(server_name, tcp))
            .await
            .map_err(|_| FetchFailure::TimedOut)?
            .map_err(|_| FetchFailure::Transport)?;
        send_http1(tls_stream, request, max_header_bytes).await
    } else {
        send_http1(tcp, request, max_header_bytes).await
    }
}

/// Opens a TCP connection directly to the first reachable pre-checked socket address.
async fn connect_checked(addrs: &[SocketAddr], connect_timeout: Duration) -> Result<TcpStream, FetchFailure> {
    let mut last_err = FetchFailure::Transport;
    for &addr in addrs {
        match time::timeout(connect_timeout, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(_)) => last_err = FetchFailure::Transport,
            Err(_) => last_err = FetchFailure::TimedOut,
        }
    }
    Err(last_err)
}

/// Builds the typed TLS [`ServerName`] for `url`'s host.
fn server_name_for(url: &Url) -> Result<ServerName<'static>, FetchFailure> {
    match url.host() {
        Some(Host::Domain(domain)) => ServerName::try_from(domain.to_owned()).map_err(|_| FetchFailure::InvalidUrl),
        Some(Host::Ipv4(v4)) => Ok(ServerName::IpAddress(v4.into())),
        Some(Host::Ipv6(v6)) => Ok(ServerName::IpAddress(v6.into())),
        None => Err(FetchFailure::InvalidUrl),
    }
}

/// Builds one HTTP/1.1 `GET` request with a generic user agent and no cookies or referrer.
fn build_request(url: &Url, kind: FetchKind) -> Result<Request<Empty<Bytes>>, FetchFailure> {
    let host = url.host_str().ok_or(FetchFailure::InvalidUrl)?;
    let host_header = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let target = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let (accept, accept_encoding) = match kind {
        FetchKind::Html => ("text/html, application/xhtml+xml;q=0.9", "gzip, deflate"),
        FetchKind::Image => ("image/png, image/jpeg, image/webp, image/gif", "identity"),
    };

    Request::builder()
        .method("GET")
        .uri(target)
        .header(HOST, host_header)
        .header(USER_AGENT, PRODUCT_USER_AGENT)
        .header(ACCEPT, accept)
        .header(ACCEPT_ENCODING, accept_encoding)
        .header(CONNECTION, "close")
        .body(Empty::new())
        .map_err(|_| FetchFailure::InvalidUrl)
}

/// Builds one HTTP/1.1 `POST` JSON request with custom headers and no cookies or referrer.
fn build_post_request(url: &Url, body: Bytes, extra_headers: &[(HeaderName, HeaderValue)]) -> Result<Request<Full<Bytes>>, FetchFailure> {
    let host = url.host_str().ok_or(FetchFailure::InvalidUrl)?;
    let host_header = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let target = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let mut builder = Request::builder()
        .method("POST")
        .uri(target)
        .header(HOST, host_header)
        .header(USER_AGENT, PRODUCT_USER_AGENT)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .header(CONTENT_TYPE, "application/json")
        .header(CONTENT_LENGTH, body.len().to_string())
        .header(CONNECTION, "close");
    for (name, value) in extra_headers {
        builder = builder.header(name, value);
    }
    builder.body(Full::new(body)).map_err(|_| FetchFailure::InvalidUrl)
}

/// Performs an HTTP/1.1 handshake over `io` with bounded header buffer and count, then sends `req`.
async fn send_http1<IO, B>(io: IO, req: Request<B>, max_header_bytes: usize) -> Result<LiveResponse, FetchFailure>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: hyper::body::Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    // Hyper requires `max_buf_size >= 8192`; enforce exact `max_header_bytes` separately afterwards.
    let buf_size = max_header_bytes.max(8_192);
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(buf_size)
        .max_headers(MAX_HEADER_COUNT)
        .handshake(TokioIo::new(io))
        .await
        .map_err(map_hyper_error)?;

    let conn_task = AbortOnDrop(tokio::spawn(async move {
        let _ = conn.await;
    }));
    let response = sender.send_request(req).await.map_err(map_hyper_error)?;
    Ok(LiveResponse { inner: response, _conn: conn_task })
}

/// Maps `hyper` header/parse errors to [`FetchFailure::HeadersTooLarge`] or [`FetchFailure::Transport`].
fn map_hyper_error(error: hyper::Error) -> FetchFailure {
    if error.is_parse_too_large() { FetchFailure::HeadersTooLarge } else { FetchFailure::Transport }
}

/// Returns `true` for standard HTTP redirect status codes that carry a `Location` header.
fn is_redirect(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

/// Enforces `max_header_bytes` across all response header names and values.
fn check_header_size(headers: &HeaderMap, max_header_bytes: usize) -> Result<(), FetchFailure> {
    let mut total = 0usize;
    for (name, value) in headers {
        total = total.saturating_add(name.as_str().len()).saturating_add(value.len()).saturating_add(4);
        if total > max_header_bytes {
            return Err(FetchFailure::HeadersTooLarge);
        }
    }
    Ok(())
}

/// Checks `Content-Type` against the expected [`FetchKind`].
///
/// HTML pages must explicitly declare `text/html` or `application/xhtml+xml`. Image downloads
/// reject obvious HTML/SVG types early and still sniff actual magic bytes after downloading.
fn check_content_type(headers: &HeaderMap, kind: FetchKind) -> Result<(), FetchFailure> {
    let media_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase());

    match kind {
        FetchKind::Html => match media_type.as_deref() {
            Some("text/html" | "application/xhtml+xml") => Ok(()),
            _ => Err(FetchFailure::UnsupportedContentType),
        },
        FetchKind::Image => match media_type.as_deref() {
            Some("text/html" | "application/xhtml+xml" | "image/svg+xml" | "application/xml" | "text/xml") => {
                Err(FetchFailure::UnsupportedContentType)
            }
            _ => Ok(()),
        },
    }
}

/// Supported response transfer content encodings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentEncoding {
    /// No compression.
    Identity,
    /// Standard gzip stream.
    Gzip,
    /// RFC 1950 zlib-wrapped deflate stream.
    Deflate,
}

/// Parses the response `Content-Encoding` header, refusing stacked or unknown encodings.
fn parse_content_encoding(headers: &HeaderMap) -> Result<ContentEncoding, FetchFailure> {
    let mut values = headers.get_all(CONTENT_ENCODING).iter();
    let Some(first) = values.next() else {
        return Ok(ContentEncoding::Identity);
    };
    if values.next().is_some() {
        return Err(FetchFailure::InvalidEncoding);
    }
    let raw = first.to_str().map_err(|_| FetchFailure::InvalidEncoding)?.trim().to_ascii_lowercase();
    match raw.as_str() {
        "" | "identity" => Ok(ContentEncoding::Identity),
        "gzip" | "x-gzip" => Ok(ContentEncoding::Gzip),
        "deflate" => Ok(ContentEncoding::Deflate),
        _ => Err(FetchFailure::InvalidEncoding),
    }
}

/// Writer that accumulates bytes up to `limit`, failing immediately on the first byte past `limit`
/// so a decompression bomb cannot allocate unbounded memory.
struct LimitedWriter {
    /// Accumulated decompressed output bytes.
    buf: Vec<u8>,
    /// Maximum number of bytes allowed in `buf`.
    limit: usize,
    /// Flipped to `true` when `write` rejects an overflow so callers distinguish size limits from
    /// malformed compressed streams.
    exceeded: bool,
}

impl LimitedWriter {
    /// Creates an empty writer bounded at `limit` bytes.
    fn new(limit: usize) -> Self {
        Self { buf: Vec::new(), limit, exceeded: false }
    }
}

impl io::Write for LimitedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.limit {
            self.exceeded = true;
            return Err(io::Error::other("decompressed body exceeded limit"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Streaming decoder wrapper supporting `identity`, `gzip`, and `deflate` with strict limits on
/// both compressed wire bytes and decompressed output bytes.
enum BoundedDecoder {
    /// Uncompressed body buffer.
    Identity(LimitedWriter),
    /// Incremental gzip decompressor writing into a bounded buffer.
    Gzip(GzDecoder<LimitedWriter>),
    /// Incremental zlib/deflate decompressor writing into a bounded buffer.
    Deflate(ZlibDecoder<LimitedWriter>),
}

impl BoundedDecoder {
    /// Creates a decoder for `encoding` capped at `limit` decompressed bytes.
    fn new(encoding: ContentEncoding, limit: usize) -> Self {
        let writer = LimitedWriter::new(limit);
        match encoding {
            ContentEncoding::Identity => Self::Identity(writer),
            ContentEncoding::Gzip => Self::Gzip(GzDecoder::new(writer)),
            ContentEncoding::Deflate => Self::Deflate(ZlibDecoder::new(writer)),
        }
    }

    /// Feeds one compressed wire chunk into the decoder.
    fn push(&mut self, chunk: &[u8]) -> Result<(), FetchFailure> {
        match self {
            Self::Identity(writer) => writer.write_all(chunk).map_err(|_| FetchFailure::BodyTooLarge),
            Self::Gzip(dec) => dec
                .write_all(chunk)
                .map_err(|_| if dec.get_ref().exceeded { FetchFailure::BodyTooLarge } else { FetchFailure::InvalidEncoding }),
            Self::Deflate(dec) => dec
                .write_all(chunk)
                .map_err(|_| if dec.get_ref().exceeded { FetchFailure::BodyTooLarge } else { FetchFailure::InvalidEncoding }),
        }
    }

    /// Finishes decompression and returns the bounded output buffer.
    fn finish(self) -> Result<Vec<u8>, FetchFailure> {
        match self {
            Self::Identity(writer) => Ok(writer.buf),
            Self::Gzip(mut dec) => {
                if dec.try_finish().is_err() {
                    return Err(if dec.get_ref().exceeded { FetchFailure::BodyTooLarge } else { FetchFailure::InvalidEncoding });
                }
                Ok(dec.finish().map_err(|_| FetchFailure::InvalidEncoding)?.buf)
            }
            Self::Deflate(mut dec) => {
                if dec.try_finish().is_err() {
                    return Err(if dec.get_ref().exceeded { FetchFailure::BodyTooLarge } else { FetchFailure::InvalidEncoding });
                }
                Ok(dec.finish().map_err(|_| FetchFailure::InvalidEncoding)?.buf)
            }
        }
    }
}

/// Reads a raw HTTP response body up to `max_body_bytes`.
///
/// When `fail_on_overflow` is `true`, exceeding `max_body_bytes` returns [`FetchFailure::BodyTooLarge`].
/// When `false`, reading stops cleanly once `max_body_bytes` bytes have been collected and drops the
/// connection so oversized receiver responses never exhaust memory.
async fn read_raw_bounded_body(
    (mut body, _conn): (Incoming, AbortOnDrop),
    max_body_bytes: usize,
    fail_on_overflow: bool,
) -> Result<Vec<u8>, FetchFailure> {
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| FetchFailure::Transport)?;
        if let Some(chunk) = frame.data_ref() {
            let remaining = max_body_bytes.saturating_sub(out.len());
            if chunk.len() > remaining {
                if fail_on_overflow {
                    return Err(FetchFailure::BodyTooLarge);
                }
                out.extend_from_slice(&chunk[..remaining]);
                break;
            }
            out.extend_from_slice(chunk);
        }
    }
    Ok(out)
}

/// Streams `body`, enforcing `max_body_bytes` on both wire input and decompressed output.
async fn read_bounded_body(
    (mut body, _conn): (Incoming, AbortOnDrop),
    encoding: ContentEncoding,
    max_body_bytes: usize,
) -> Result<Vec<u8>, FetchFailure> {
    let mut decoder = BoundedDecoder::new(encoding, max_body_bytes);
    let mut wire_bytes = 0usize;

    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| FetchFailure::Transport)?;
        if let Some(chunk) = frame.data_ref() {
            wire_bytes = wire_bytes.saturating_add(chunk.len());
            if wire_bytes > max_body_bytes {
                return Err(FetchFailure::BodyTooLarge);
            }
            decoder.push(chunk)?;
        }
    }
    decoder.finish()
}

/// Verifies magic bytes are a safe raster web image (never SVG or HTML), decodes with strict
/// memory limits, applies EXIF orientation, resizes to fit [`PREVIEW_IMAGE_MAX_SIDE`], and
/// re-encodes as PNG or JPEG.
fn process_preview_image(bytes: &[u8]) -> Option<ProcessedImage> {
    let sniffed = infer::get(bytes)?.mime_type();
    if !matches!(sniffed, "image/png" | "image/jpeg" | "image/gif" | "image/webp") {
        return None;
    }

    let mut limits = Limits::no_limits();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_BYTES);

    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().ok()?;
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (raw_w, raw_h) = decoder.dimensions();
    if raw_w == 0 || raw_h == 0 || raw_w > MAX_IMAGE_SIDE || raw_h > MAX_IMAGE_SIDE || decoder.total_bytes() > MAX_IMAGE_DECODE_BYTES {
        return None;
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);

    let resized = if image.width() > PREVIEW_IMAGE_MAX_SIDE || image.height() > PREVIEW_IMAGE_MAX_SIDE {
        image.thumbnail(PREVIEW_IMAGE_MAX_SIDE, PREVIEW_IMAGE_MAX_SIDE)
    } else {
        image
    };
    let width = i32::try_from(resized.width()).ok()?;
    let height = i32::try_from(resized.height()).ok()?;

    let mut out = Vec::new();
    let media_type = if resized.color().has_alpha() {
        resized.write_to(&mut Cursor::new(&mut out), ImageFormat::Png).ok()?;
        "image/png"
    } else {
        let rgb = resized.to_rgb8();
        let mut encoder = JpegEncoder::new_with_quality(&mut out, 82);
        encoder.encode_image(&rgb).ok()?;
        "image/jpeg"
    };
    Some(ProcessedImage { width, height, bytes: Bytes::from(out), media_type })
}

/// Unit tests for URL checks, decompression bombs, content types, and SVG/HTML image rejection.
#[cfg(test)]
mod tests {
    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::*;

    /// One workspace can't take more than its share of slots, and a dropped permit frees its slot.
    #[test]
    fn fetch_slots_are_limited_and_come_back() {
        let limiter = FetchLimiter::new(3, 2);
        let (busy, other) = (WorkspaceId::new(), WorkspaceId::new());
        let first = limiter.try_acquire(busy).expect("the first slot is free");
        let _second = limiter.try_acquire(busy).expect("the second slot is free");
        assert!(limiter.try_acquire(busy).is_none());
        assert_eq!(limiter.full_workspaces(), [busy]);

        let _third = limiter.try_acquire(other).expect("another workspace has its own slots");
        assert_eq!(limiter.free(), 0);
        assert!(limiter.try_acquire(other).is_none());

        drop(first);
        assert!(limiter.full_workspaces().is_empty());
        assert!(limiter.try_acquire(other).is_some());
    }

    /// Schemes, credentials, control bytes, length, and non-default ports are validated strictly.
    #[test]
    fn url_validation_enforces_scheme_ports_and_no_credentials() {
        assert!(validate_url("https://example.com/path", &[]).is_ok());
        assert!(validate_url("http://example.com:80/path", &[]).is_ok());
        assert!(validate_url("https://example.com:443/path#frag", &[]).is_ok());

        for bad in [
            "ftp://example.com/file",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "https://user:pass@example.com/",
            "https://user@example.com/",
            "http://example.com:8080/",
            "https://example.com:8443/",
            "http://example.com:443/",
            "https://example.com:80/",
        ] {
            assert_eq!(validate_url(bad, &[]), Err(FetchFailure::InvalidUrl), "{bad} must be rejected");
        }
    }

    /// A tiny gzip payload that expands past the byte limit fails with `BodyTooLarge`.
    #[test]
    fn gzip_bomb_is_refused_after_decompression_limit() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(&vec![b'A'; 100_000]).unwrap();
        let compressed = encoder.finish().unwrap();
        // Compressed size is well under 1 KiB, but decompressed size is 100 KiB.
        assert!(compressed.len() < 1024);

        let mut dec = BoundedDecoder::new(ContentEncoding::Gzip, 4_096);
        let result = dec.push(&compressed).and_then(|()| dec.finish());
        assert_eq!(result, Err(FetchFailure::BodyTooLarge));
    }

    /// Preview image processing accepts PNG/JPEG and refuses SVG and HTML payloads.
    #[test]
    fn preview_image_processing_refuses_svg_and_html() {
        assert!(process_preview_image(b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>").is_none());
        assert!(process_preview_image(b"<!doctype html><html><body>hi</body></html>").is_none());

        let img = image::RgbImage::from_pixel(16, 12, image::Rgb([10, 20, 30]));
        let mut png = Vec::new();
        img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png).unwrap();
        let processed = process_preview_image(&png).expect("valid PNG should re-encode");
        assert_eq!((processed.width, processed.height), (16, 12));
        assert_eq!(processed.media_type, "image/jpeg");
    }

    /// HTTPS-only callback URL validation refuses plain HTTP in production and allows only explicit
    /// loopback targets in tests.
    #[test]
    fn https_url_validation_requires_https_except_for_allowed_loopback() {
        assert!(validate_https_url("https://hooks.example.com/events", &[]).is_ok());
        assert!(validate_https_url("https://hooks.example.com:443/events", &[]).is_ok());
        for bad in [
            "http://hooks.example.com/events",
            "http://127.0.0.1:8080/events",
            "https://hooks.example.com:8443/events",
            "https://user:pass@hooks.example.com/events",
            "ftp://hooks.example.com/events",
        ] {
            assert_eq!(validate_https_url(bad, &[]), Err(FetchFailure::InvalidUrl), "{bad} must be rejected");
        }

        let local: SocketAddr = "127.0.0.1:41234".parse().unwrap();
        assert!(validate_https_url("http://127.0.0.1:41234/events", &[local]).is_ok());
        assert_eq!(validate_https_url("http://127.0.0.1:41235/events", &[local]), Err(FetchFailure::InvalidUrl));
    }
}
