//! Safe outbound HTTP/1.1 + rustls client for OpenID Connect discovery, JWKS, and token exchange.
//!
//! Every request validates its URL, resolves DNS directly, verifies every resolved address against
//! [`is_public_ip`](crate::links::addr::is_public_ip) (plus optional private-network opt-in for self-hosted providers like Keycloak,
//! while keeping link-local and cloud metadata blocked), pins the TCP connection to a checked
//! socket address, enforces strict header, body, and time limits, and refuses cross-host redirects.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use axum::body::Bytes;
use http::header::{ACCEPT, ACCEPT_ENCODING, AUTHORIZATION, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, LOCATION, USER_AGENT};
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use rivet_core::links::MAX_URL_LEN;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio::task::JoinHandle;
use tokio::time;
use tokio_rustls::TlsConnector;
use url::{Host, Url};

use crate::links::addr::is_public_ip;

/// Maximum same-origin redirects followed on `GET` requests (discovery and JWKS).
const MAX_GET_REDIRECTS: usize = 3;

/// Maximum number of response headers accepted on one hop.
const MAX_HEADER_COUNT: usize = 64;

/// Generic user agent identifying only Rivet.
const USER_AGENT_VALUE: &str = "Rivet";

/// Failure categories for an outbound OIDC request. Never carries URLs, tokens, or response bodies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OidcFetchError {
    /// URL failed scheme, credential, length, host, or port checks.
    InvalidUrl,
    /// DNS lookup failed or returned no addresses.
    DnsFailed,
    /// At least one resolved IP address is blocked by the outbound address policy.
    DisallowedAddress,
    /// Redirect was disallowed (cross-host, on `POST`, missing `Location`, or too many hops).
    RedirectRefused,
    /// Connection, TLS handshake, or response read exceeded its time limit.
    TimedOut,
    /// Response HTTP status was not 2xx.
    HttpStatus(u16),
    /// Response headers exceeded byte or count limits.
    HeadersTooLarge,
    /// Response body exceeded byte limit.
    BodyTooLarge,
    /// Underlying TCP, TLS, or HTTP transport error.
    Transport,
}

impl OidcFetchError {
    /// Static label safe for structured server logs.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidUrl => "invalid_url",
            Self::DnsFailed => "dns_failed",
            Self::DisallowedAddress => "disallowed_address",
            Self::RedirectRefused => "redirect_refused",
            Self::TimedOut => "timed_out",
            Self::HttpStatus(_) => "http_status",
            Self::HeadersTooLarge => "headers_too_large",
            Self::BodyTooLarge => "body_too_large",
            Self::Transport => "transport",
        }
    }
}

/// Bounds and address policy for outbound OpenID Connect requests.
#[derive(Clone, Debug)]
pub(crate) struct OidcFetchConfig {
    /// Time limit for one DNS lookup, TCP connect, or TLS handshake.
    pub connect_timeout: Duration,
    /// Total time limit across all hops and body reads.
    pub total_timeout: Duration,
    /// Maximum total bytes of HTTP response headers accepted per hop.
    pub max_header_bytes: usize,
    /// Maximum response body size in bytes.
    pub max_body_bytes: usize,
    /// Operator opt-in allowing RFC 1918, IPv6 ULA, and loopback addresses (for self-hosted IdPs).
    pub allow_private_ips: bool,
    /// Test-only loopback `(ip, port)` targets where plain HTTP is permitted. Empty in production.
    pub allowed_loopback_targets: Vec<SocketAddr>,
}

/// Validates a provider endpoint URL (issuer, discovery, JWKS, or token endpoint) against scheme,
/// credential, length, and port rules.
///
/// Production requires `https://` on port 443 (or any port when `allow_private_ips` is set).
/// Plain `http://` is permitted only for explicit test loopback targets in
/// `allowed_loopback_targets`.
pub(crate) fn validate_provider_url(raw: &str, config: &OidcFetchConfig) -> Result<Url, OidcFetchError> {
    if raw.is_empty() || raw.len() > MAX_URL_LEN || raw.chars().any(char::is_control) {
        return Err(OidcFetchError::InvalidUrl);
    }
    let mut url = Url::parse(raw).map_err(|_| OidcFetchError::InvalidUrl)?;
    if !url.username().is_empty() || url.password().is_some() || url.host().is_none() || url.cannot_be_a_base() {
        return Err(OidcFetchError::InvalidUrl);
    }
    match url.scheme() {
        "https" => {
            if let Some(port) = url.port()
                && port != 443
                && !config.allow_private_ips
                && !config.allowed_loopback_targets.iter().any(|t| t.port() == port)
            {
                return Err(OidcFetchError::InvalidUrl);
            }
        }
        "http" => {
            // Plain HTTP is never allowed in production; only explicit test loopback targets allow it.
            let Some(port) = url.port() else {
                return Err(OidcFetchError::InvalidUrl);
            };
            if !config.allowed_loopback_targets.iter().any(|t| t.port() == port) {
                return Err(OidcFetchError::InvalidUrl);
            }
        }
        _ => return Err(OidcFetchError::InvalidUrl),
    }
    url.set_fragment(None);
    Ok(url)
}

/// Performs a safe HTTP/1.1 `GET` request expecting JSON, following up to [`MAX_GET_REDIRECTS`]
/// redirects only when they stay on the exact same origin `(scheme, host, port)`.
pub(crate) async fn get_json(raw_url: &str, tls: &TlsConnector, config: &OidcFetchConfig) -> Result<Vec<u8>, OidcFetchError> {
    let initial = validate_provider_url(raw_url, config)?;
    time::timeout(config.total_timeout, get_loop(initial, tls, config)).await.map_err(|_| OidcFetchError::TimedOut)?
}

/// Performs a safe HTTP/1.1 `POST` with `application/x-www-form-urlencoded` body expecting JSON.
///
/// Never follows redirects so authorization codes and client secrets are never forwarded.
pub(crate) async fn post_form_json(
    raw_url: &str,
    form_body: Vec<u8>,
    basic_auth: Option<&str>,
    tls: &TlsConnector,
    config: &OidcFetchConfig,
) -> Result<Vec<u8>, OidcFetchError> {
    let url = validate_provider_url(raw_url, config)?;
    let auth_owned = basic_auth.map(str::to_owned);
    time::timeout(config.total_timeout, async move {
        let addrs = resolve_and_check(&url, config).await?;
        let request = build_request(&url, Method::POST, Some(form_body), auth_owned.as_deref())?;
        let response = send_one_hop(&url, &addrs, request, tls, config).await?;
        let status = response.status();
        check_header_size(response.headers(), config.max_header_bytes)?;
        if is_redirect(status) {
            return Err(OidcFetchError::RedirectRefused);
        }
        if !status.is_success() {
            return Err(OidcFetchError::HttpStatus(status.as_u16()));
        }
        read_bounded_body(response.into_body(), config.max_body_bytes).await
    })
    .await
    .map_err(|_| OidcFetchError::TimedOut)?
}

/// Runs the bounded same-origin redirect loop for `GET` requests.
async fn get_loop(mut current: Url, tls: &TlsConnector, config: &OidcFetchConfig) -> Result<Vec<u8>, OidcFetchError> {
    let initial_origin = origin_key(&current)?;
    for hop in 0..=MAX_GET_REDIRECTS {
        let addrs = resolve_and_check(&current, config).await?;
        let request = build_request(&current, Method::GET, None, None)?;
        let response = send_one_hop(&current, &addrs, request, tls, config).await?;
        let status = response.status();
        check_header_size(response.headers(), config.max_header_bytes)?;

        if is_redirect(status) {
            if hop == MAX_GET_REDIRECTS {
                return Err(OidcFetchError::RedirectRefused);
            }
            let loc = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or(OidcFetchError::RedirectRefused)?;
            let next = current.join(loc).map_err(|_| OidcFetchError::RedirectRefused)?;
            let next = validate_provider_url(next.as_str(), config)?;
            // Refuse any redirect that changes scheme, host, or port.
            if origin_key(&next)? != initial_origin {
                return Err(OidcFetchError::RedirectRefused);
            }
            current = next;
            continue;
        }

        if !status.is_success() {
            return Err(OidcFetchError::HttpStatus(status.as_u16()));
        }
        return read_bounded_body(response.into_body(), config.max_body_bytes).await;
    }
    Err(OidcFetchError::RedirectRefused)
}

/// Extracts `(scheme, lowercased host, effective port)` to enforce same-origin redirects.
fn origin_key(url: &Url) -> Result<(String, String, u16), OidcFetchError> {
    let host = url.host_str().ok_or(OidcFetchError::InvalidUrl)?.to_ascii_lowercase();
    let port = url.port_or_known_default().ok_or(OidcFetchError::InvalidUrl)?;
    Ok((url.scheme().to_owned(), host, port))
}

/// Resolves `url`'s host directly and checks every resolved socket address against the address policy.
async fn resolve_and_check(url: &Url, config: &OidcFetchConfig) -> Result<Vec<SocketAddr>, OidcFetchError> {
    let port = url.port_or_known_default().ok_or(OidcFetchError::InvalidUrl)?;
    let addrs: Vec<SocketAddr> = match url.host() {
        Some(Host::Ipv4(v4)) => vec![SocketAddr::new(v4.into(), port)],
        Some(Host::Ipv6(v6)) => vec![SocketAddr::new(v6.into(), port)],
        Some(Host::Domain(domain)) => {
            if domain.is_empty() || domain.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) {
                return Err(OidcFetchError::InvalidUrl);
            }
            let resolved = time::timeout(config.connect_timeout, lookup_host((domain, port)))
                .await
                .map_err(|_| OidcFetchError::TimedOut)?
                .map_err(|_| OidcFetchError::DnsFailed)?;
            resolved.collect()
        }
        None => return Err(OidcFetchError::InvalidUrl),
    };
    if addrs.is_empty() {
        return Err(OidcFetchError::DnsFailed);
    }
    if addrs.iter().any(|&addr| !is_allowed_oidc_target(addr, url.scheme(), config)) {
        return Err(OidcFetchError::DisallowedAddress);
    }
    Ok(addrs)
}

/// Returns `true` when `addr` is permitted under `config` for an OIDC fetch with `scheme`.
pub(crate) fn is_allowed_oidc_target(addr: SocketAddr, scheme: &str, config: &OidcFetchConfig) -> bool {
    if addr.ip().is_loopback() && config.allowed_loopback_targets.contains(&addr) {
        return matches!(scheme, "http" | "https");
    }
    if scheme != "https" {
        return false;
    }
    if is_public_ip(addr.ip()) {
        return addr.port() == 443 || config.allow_private_ips;
    }
    config.allow_private_ips && is_operator_private_ip(addr.ip())
}

/// Returns `true` for RFC 1918 private IPv4, IPv6 ULA (`fc00::/7`), and loopback addresses allowed
/// when the operator opts in for a self-hosted provider like Keycloak.
///
/// Always returns `false` for link-local and cloud metadata (`169.254.0.0/16`, `fe80::/10`),
/// unspecified (`0.0.0.0/8`, `::`), multicast, broadcast, and other special ranges.
fn is_operator_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Aborts the background HTTP/1.1 connection driver when dropped so sockets close on cancel/timeout.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Wraps a `hyper` response together with its connection-driver drop guard.
struct LiveResponse {
    /// Incoming HTTP response.
    inner: http::Response<Incoming>,
    /// Connection driver aborted automatically on drop.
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

/// Builds one HTTP/1.1 request with `Accept: application/json`, `Accept-Encoding: identity`, and
/// no cookies or referrer.
fn build_request(
    url: &Url,
    method: Method,
    form_body: Option<Vec<u8>>,
    basic_auth: Option<&str>,
) -> Result<Request<Full<Bytes>>, OidcFetchError> {
    let host = url.host_str().ok_or(OidcFetchError::InvalidUrl)?;
    let host_header = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let target = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let mut builder = Request::builder()
        .method(method)
        .uri(target)
        .header(HOST, host_header)
        .header(USER_AGENT, USER_AGENT_VALUE)
        .header(ACCEPT, "application/json")
        .header(ACCEPT_ENCODING, "identity")
        .header(CONNECTION, "close");
    if let Some(auth) = basic_auth {
        builder = builder.header(AUTHORIZATION, auth);
    }
    let body_bytes = match form_body {
        Some(bytes) => {
            builder = builder.header(CONTENT_TYPE, "application/x-www-form-urlencoded").header(CONTENT_LENGTH, bytes.len().to_string());
            Bytes::from(bytes)
        }
        None => Bytes::new(),
    };
    builder.body(Full::new(body_bytes)).map_err(|_| OidcFetchError::InvalidUrl)
}

/// Connects directly to one pre-checked socket address, wraps TLS for `https`, and sends `request`.
async fn send_one_hop(
    url: &Url,
    addrs: &[SocketAddr],
    request: Request<Full<Bytes>>,
    tls: &TlsConnector,
    config: &OidcFetchConfig,
) -> Result<LiveResponse, OidcFetchError> {
    let tcp = connect_checked(addrs, config.connect_timeout).await?;
    if url.scheme() == "https" {
        let server_name = server_name_for(url)?;
        let tls_stream = time::timeout(config.connect_timeout, tls.connect(server_name, tcp))
            .await
            .map_err(|_| OidcFetchError::TimedOut)?
            .map_err(|_| OidcFetchError::Transport)?;
        send_http1(tls_stream, request, config.max_header_bytes).await
    } else {
        send_http1(tcp, request, config.max_header_bytes).await
    }
}

/// Opens a TCP stream directly to the first reachable pre-checked socket address.
async fn connect_checked(addrs: &[SocketAddr], connect_timeout: Duration) -> Result<TcpStream, OidcFetchError> {
    let mut last_err = OidcFetchError::Transport;
    for &addr in addrs {
        match time::timeout(connect_timeout, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(_)) => last_err = OidcFetchError::Transport,
            Err(_) => last_err = OidcFetchError::TimedOut,
        }
    }
    Err(last_err)
}

/// Builds the typed rustls [`ServerName`] for `url`'s host.
fn server_name_for(url: &Url) -> Result<ServerName<'static>, OidcFetchError> {
    match url.host() {
        Some(Host::Domain(domain)) => ServerName::try_from(domain.to_owned()).map_err(|_| OidcFetchError::InvalidUrl),
        Some(Host::Ipv4(v4)) => Ok(ServerName::IpAddress(v4.into())),
        Some(Host::Ipv6(v6)) => Ok(ServerName::IpAddress(v6.into())),
        None => Err(OidcFetchError::InvalidUrl),
    }
}

/// Performs an HTTP/1.1 handshake over `io` with bounded headers, then sends `req`.
async fn send_http1<IO>(io: IO, req: Request<Full<Bytes>>, max_header_bytes: usize) -> Result<LiveResponse, OidcFetchError>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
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

/// Maps `hyper` errors to [`OidcFetchError::HeadersTooLarge`] or [`OidcFetchError::Transport`].
fn map_hyper_error(error: hyper::Error) -> OidcFetchError {
    if error.is_parse_too_large() { OidcFetchError::HeadersTooLarge } else { OidcFetchError::Transport }
}

/// Returns `true` for standard HTTP redirect status codes.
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

/// Enforces `max_header_bytes` across all response headers.
fn check_header_size(headers: &HeaderMap, max_header_bytes: usize) -> Result<(), OidcFetchError> {
    let mut total = 0usize;
    for (name, value) in headers {
        total = total.saturating_add(name.as_str().len()).saturating_add(value.len()).saturating_add(4);
        if total > max_header_bytes {
            return Err(OidcFetchError::HeadersTooLarge);
        }
    }
    Ok(())
}

/// Reads an HTTP response body up to `max_body_bytes`, failing immediately on overflow.
async fn read_bounded_body((mut body, _conn): (Incoming, AbortOnDrop), max_body_bytes: usize) -> Result<Vec<u8>, OidcFetchError> {
    let mut out = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| OidcFetchError::Transport)?;
        if let Some(chunk) = frame.data_ref() {
            if out.len().saturating_add(chunk.len()) > max_body_bytes {
                return Err(OidcFetchError::BodyTooLarge);
            }
            out.extend_from_slice(chunk);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Confirms private IP opt-in opens RFC 1918/ULA/loopback while keeping metadata and link-local blocked.
    #[test]
    fn address_policy_blocks_private_by_default_and_always_blocks_metadata() {
        let strict = OidcFetchConfig {
            connect_timeout: Duration::from_secs(3),
            total_timeout: Duration::from_secs(10),
            max_header_bytes: 32 * 1024,
            max_body_bytes: 256 * 1024,
            allow_private_ips: false,
            allowed_loopback_targets: Vec::new(),
        };
        let mut private_ok = strict.clone();
        private_ok.allow_private_ips = true;

        let public_https: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let private_keycloak: SocketAddr = "10.0.1.5:8443".parse().unwrap();
        let metadata: SocketAddr = "169.254.169.254:443".parse().unwrap();
        let ipv6_metadata: SocketAddr = "[fe80::1]:443".parse().unwrap();

        assert!(is_allowed_oidc_target(public_https, "https", &strict));
        assert!(!is_allowed_oidc_target(public_https, "http", &strict));
        assert!(!is_allowed_oidc_target(private_keycloak, "https", &strict));
        assert!(is_allowed_oidc_target(private_keycloak, "https", &private_ok));
        assert!(!is_allowed_oidc_target(metadata, "https", &strict));
        assert!(!is_allowed_oidc_target(metadata, "https", &private_ok));
        assert!(!is_allowed_oidc_target(ipv6_metadata, "https", &private_ok));
    }
}
