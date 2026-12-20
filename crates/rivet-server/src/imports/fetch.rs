//! Safe outbound HTTPS file downloader for Slack export file URLs.
//!
//! Only contacts Slack's own file hosts over HTTPS (port 443) in production, verifies every
//! redirect hop against the exact same host and public-IP rules, pins DNS before connecting so
//! DNS cannot rebind, sends the optional Slack Bearer token strictly to verified Slack hosts,
//! streams bytes straight into object storage with a hard size cap, and never includes URLs,
//! query strings, or tokens in logs or error messages.

use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Bytes;
use http::header::{AUTHORIZATION, CONNECTION, CONTENT_LENGTH, HOST, LOCATION, USER_AGENT};
use http::{HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt as _, Empty};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use rivet_core::account::Secret;
use rivet_core::links::MAX_URL_LEN;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, lookup_host};
use tokio::task::JoinHandle;
use tokio::time;
use tokio_rustls::TlsConnector;
use url::{Host, Url};

use crate::files::SNIFF_BYTES;
use crate::links::addr::is_allowed_target;
use crate::storage::Upload;

/// Maximum number of HTTP redirects followed while fetching one Slack file.
const MAX_REDIRECTS: usize = 5;
/// Maximum response headers accepted per hop.
const MAX_HEADER_COUNT: usize = 64;
/// Maximum total response header bytes accepted per hop (32 KiB).
const MAX_HEADER_BYTES: usize = 32 * 1024;
/// Slack-owned host suffixes permitted for remote file downloads in production.
const SLACK_HOST_SUFFIXES: &[&str] = &["slack.com", "slack-files.com", "slack-edge.com", "slack-imgs.com"];

/// Failure reason for one remote Slack file download. Never carries URLs or tokens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlackDownloadError {
    /// URL was malformed or used a disallowed scheme, port, or host outside Slack's domains.
    DisallowedHost,
    /// DNS resolution failed or returned a non-public address.
    DisallowedAddress,
    /// Redirect chain exceeded limit, lacked `Location`, or pointed outside Slack's hosts.
    BadRedirect,
    /// Connecting, TLS handshake, or reading the file timed out.
    TimedOut,
    /// Slack returned a non-success HTTP status (recorded separately so the report can note it).
    HttpStatus(u16),
    /// Downloaded file exceeded the server's `max_file_bytes` cap.
    TooLarge,
    /// Network, TLS, HTTP, or storage error.
    Transport,
}

impl SlackDownloadError {
    /// Plain, actionable, secret-free note safe for the import report.
    #[must_use]
    pub(crate) fn report_reason(self) -> String {
        match self {
            Self::DisallowedHost => "File download blocked because the URL is not on a Slack HTTPS host.".to_owned(),
            Self::DisallowedAddress => "File download blocked because the host resolved to a disallowed network address.".to_owned(),
            Self::BadRedirect => "File download blocked because a redirect left Slack's HTTPS hosts or looped.".to_owned(),
            Self::TimedOut => "File download timed out.".to_owned(),
            Self::HttpStatus(code) => format!("Slack returned HTTP {code} when downloading this file."),
            Self::TooLarge => "File exceeded the server's maximum file upload size.".to_owned(),
            Self::Transport => "File download failed because of a network or storage error.".to_owned(),
        }
    }
}

/// Configuration for one remote Slack file download.
#[derive(Clone, Debug)]
pub(crate) struct SlackDownloadConfig {
    /// Connect and DNS timeout per hop.
    pub connect_timeout: Duration,
    /// Total timeout across all hops and body streaming.
    pub total_timeout: Duration,
    /// Hard byte cap enforced while streaming into storage.
    pub max_file_bytes: u64,
    /// Explicit loopback `(ip, port)` targets permitted for tests only; always empty in production.
    pub allowed_loopback_targets: Vec<SocketAddr>,
}

/// Result of streaming one downloaded Slack file straight into [`Upload`].
#[derive(Debug)]
pub(crate) struct DownloadedFile {
    /// Exact byte length written to storage.
    pub size: u64,
    /// Leading [`SNIFF_BYTES`] captured while streaming, for magic-byte sniffing.
    pub head: Vec<u8>,
}

/// Returns `true` when `host` is an exact Slack file domain or a subdomain of one.
#[must_use]
pub(crate) fn is_slack_file_host(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    if lower.is_empty() || lower.ends_with('.') {
        return false;
    }
    SLACK_HOST_SUFFIXES.iter().any(|suffix| {
        lower == *suffix
            || (lower.len() > suffix.len() + 1 && lower.ends_with(suffix) && lower.as_bytes()[lower.len() - suffix.len() - 1] == b'.')
    })
}

/// Validates a Slack file download URL (initial or redirect target), enforcing HTTPS on port 443
/// and [`is_slack_file_host`] in production, or an explicit test loopback target when configured.
pub(crate) fn validate_slack_file_url(raw: &str, allowed_loopback_targets: &[SocketAddr]) -> Result<Url, SlackDownloadError> {
    if raw.is_empty() || raw.len() > MAX_URL_LEN || raw.chars().any(char::is_control) {
        return Err(SlackDownloadError::DisallowedHost);
    }
    let mut url = Url::parse(raw).map_err(|_| SlackDownloadError::DisallowedHost)?;
    if !url.username().is_empty() || url.password().is_some() || url.cannot_be_a_base() {
        return Err(SlackDownloadError::DisallowedHost);
    }
    url.set_fragment(None);

    // Check explicit test loopback target first so integration tests can mock a local Slack host
    // without relaxing production HTTPS + Slack domain rules.
    if !allowed_loopback_targets.is_empty()
        && let Some(port) = url.port()
        && matches!(url.scheme(), "http" | "https")
    {
        match url.host() {
            Some(Host::Ipv4(v4)) if v4.is_loopback() && allowed_loopback_targets.contains(&SocketAddr::new(v4.into(), port)) => {
                return Ok(url);
            }
            Some(Host::Ipv6(v6)) if v6.is_loopback() && allowed_loopback_targets.contains(&SocketAddr::new(v6.into(), port)) => {
                return Ok(url);
            }
            _ => {}
        }
    }

    if url.scheme() != "https" {
        return Err(SlackDownloadError::DisallowedHost);
    }
    if let Some(port) = url.port()
        && port != 443
    {
        return Err(SlackDownloadError::DisallowedHost);
    }
    match url.host() {
        Some(Host::Domain(domain)) if is_slack_file_host(domain) => Ok(url),
        _ => Err(SlackDownloadError::DisallowedHost),
    }
}

/// Downloads a Slack file from `raw_url` with optional `token`, streaming directly into `upload`.
pub(crate) async fn download_slack_file(
    raw_url: &str,
    token: Option<&Secret>,
    tls: &TlsConnector,
    config: &SlackDownloadConfig,
    upload: &mut Upload,
) -> Result<DownloadedFile, SlackDownloadError> {
    let initial = validate_slack_file_url(raw_url, &config.allowed_loopback_targets)?;
    time::timeout(config.total_timeout, download_loop(initial, token, tls, config, upload))
        .await
        .map_err(|_| SlackDownloadError::TimedOut)?
}

/// Runs the checked redirect loop and streams the final response body into `upload`.
async fn download_loop(
    mut current: Url,
    token: Option<&Secret>,
    tls: &TlsConnector,
    config: &SlackDownloadConfig,
    upload: &mut Upload,
) -> Result<DownloadedFile, SlackDownloadError> {
    for hop in 0..=MAX_REDIRECTS {
        let addrs = resolve_and_check(&current, config.connect_timeout, &config.allowed_loopback_targets).await?;
        let response = send_one_hop(&current, &addrs, token, tls, config.connect_timeout).await?;
        let status = response.status();
        check_headers(response.headers())?;

        if matches!(
            status,
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            if hop == MAX_REDIRECTS {
                return Err(SlackDownloadError::BadRedirect);
            }
            let loc = response
                .headers()
                .get(LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .ok_or(SlackDownloadError::BadRedirect)?;
            let next = current.join(loc).map_err(|_| SlackDownloadError::BadRedirect)?;
            current =
                validate_slack_file_url(next.as_str(), &config.allowed_loopback_targets).map_err(|_| SlackDownloadError::BadRedirect)?;
            continue;
        }

        if !status.is_success() {
            return Err(SlackDownloadError::HttpStatus(status.as_u16()));
        }

        if let Some(len) = response.headers().get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<u64>().ok())
            && len > config.max_file_bytes
        {
            return Err(SlackDownloadError::TooLarge);
        }

        let (mut body, _conn) = response.into_body();
        let mut head = Vec::with_capacity(SNIFF_BYTES);
        let mut size = 0u64;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| SlackDownloadError::Transport)?;
            if let Ok(chunk) = frame.into_data() {
                if chunk.is_empty() {
                    continue;
                }
                let next = size.saturating_add(chunk.len() as u64);
                if next > config.max_file_bytes {
                    return Err(SlackDownloadError::TooLarge);
                }
                size = next;
                if head.len() < SNIFF_BYTES {
                    let take = (SNIFF_BYTES - head.len()).min(chunk.len());
                    head.extend_from_slice(&chunk[..take]);
                }
                upload.write(chunk).await.map_err(|_| SlackDownloadError::Transport)?;
            }
        }
        return Ok(DownloadedFile { size, head });
    }
    Err(SlackDownloadError::BadRedirect)
}

/// Resolves `url`'s host directly and checks every resolved address against [`is_allowed_target`].
async fn resolve_and_check(
    url: &Url,
    connect_timeout: Duration,
    allowed_loopback_targets: &[SocketAddr],
) -> Result<Vec<SocketAddr>, SlackDownloadError> {
    let port = url.port_or_known_default().ok_or(SlackDownloadError::DisallowedHost)?;
    let addrs: Vec<SocketAddr> = match url.host() {
        Some(Host::Ipv4(v4)) => vec![SocketAddr::new(v4.into(), port)],
        Some(Host::Ipv6(v6)) => vec![SocketAddr::new(v6.into(), port)],
        Some(Host::Domain(domain)) => {
            let resolved = time::timeout(connect_timeout, lookup_host((domain, port)))
                .await
                .map_err(|_| SlackDownloadError::TimedOut)?
                .map_err(|_| SlackDownloadError::DisallowedAddress)?;
            resolved.collect()
        }
        None => return Err(SlackDownloadError::DisallowedHost),
    };
    if addrs.is_empty() || addrs.iter().any(|&addr| !is_allowed_target(addr, url.scheme(), allowed_loopback_targets)) {
        return Err(SlackDownloadError::DisallowedAddress);
    }
    Ok(addrs)
}

/// Aborts the background HTTP/1.1 connection driver when dropped.
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Active HTTP response paired with its background connection driver guard.
struct LiveResponse {
    /// Incoming HTTP response from `hyper`.
    inner: http::Response<Incoming>,
    /// Connection driver aborted automatically on drop.
    _conn: AbortOnDrop,
}

impl LiveResponse {
    /// HTTP status code.
    fn status(&self) -> StatusCode {
        self.inner.status()
    }

    /// HTTP response headers.
    fn headers(&self) -> &HeaderMap {
        self.inner.headers()
    }

    /// Unwraps the incoming body and its connection guard.
    fn into_body(self) -> (Incoming, AbortOnDrop) {
        (self.inner.into_body(), self._conn)
    }
}

/// Connects to a checked address and sends one HTTP/1.1 `GET` request with optional Bearer auth.
async fn send_one_hop(
    url: &Url,
    addrs: &[SocketAddr],
    token: Option<&Secret>,
    tls: &TlsConnector,
    connect_timeout: Duration,
) -> Result<LiveResponse, SlackDownloadError> {
    let host = url.host_str().ok_or(SlackDownloadError::DisallowedHost)?;
    let host_header = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    };
    let target = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let mut builder =
        Request::builder().method("GET").uri(target).header(HOST, host_header).header(USER_AGENT, "Rivet").header(CONNECTION, "close");
    if let Some(tok) = token {
        let trimmed = tok.expose().trim();
        if !trimmed.is_empty() {
            builder = builder.header(AUTHORIZATION, format!("Bearer {trimmed}"));
        }
    }
    let request = builder.body(Empty::<Bytes>::new()).map_err(|_| SlackDownloadError::DisallowedHost)?;

    let tcp = connect_checked(addrs, connect_timeout).await?;
    if url.scheme() == "https" {
        let server_name = match url.host() {
            Some(Host::Domain(domain)) => ServerName::try_from(domain.to_owned()).map_err(|_| SlackDownloadError::DisallowedHost)?,
            Some(Host::Ipv4(v4)) => ServerName::IpAddress(v4.into()),
            Some(Host::Ipv6(v6)) => ServerName::IpAddress(v6.into()),
            None => return Err(SlackDownloadError::DisallowedHost),
        };
        let tls_stream = time::timeout(connect_timeout, tls.connect(server_name, tcp))
            .await
            .map_err(|_| SlackDownloadError::TimedOut)?
            .map_err(|_| SlackDownloadError::Transport)?;
        send_http1(tls_stream, request).await
    } else {
        send_http1(tcp, request).await
    }
}

/// Opens a TCP connection directly to the first reachable checked socket address.
async fn connect_checked(addrs: &[SocketAddr], connect_timeout: Duration) -> Result<TcpStream, SlackDownloadError> {
    let mut last_err = SlackDownloadError::Transport;
    for &addr in addrs {
        match time::timeout(connect_timeout, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(_)) => last_err = SlackDownloadError::Transport,
            Err(_) => last_err = SlackDownloadError::TimedOut,
        }
    }
    Err(last_err)
}

/// Runs the HTTP/1.1 handshake and sends `request` over `io`.
async fn send_http1<IO>(io: IO, request: Request<Empty<Bytes>>) -> Result<LiveResponse, SlackDownloadError>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(MAX_HEADER_BYTES)
        .max_headers(MAX_HEADER_COUNT)
        .handshake(TokioIo::new(io))
        .await
        .map_err(|_| SlackDownloadError::Transport)?;
    let conn_task = AbortOnDrop(tokio::spawn(async move {
        let _ = conn.await;
    }));
    let response = sender.send_request(request).await.map_err(|_| SlackDownloadError::Transport)?;
    Ok(LiveResponse { inner: response, _conn: conn_task })
}

/// Enforces total response header byte cap.
fn check_headers(headers: &HeaderMap) -> Result<(), SlackDownloadError> {
    let mut total = 0usize;
    for (name, value) in headers {
        total = total.saturating_add(name.as_str().len()).saturating_add(value.len()).saturating_add(4);
        if total > MAX_HEADER_BYTES {
            return Err(SlackDownloadError::Transport);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    //! Unit tests for Slack host allowlisting and HTTPS URL validation.

    use super::*;

    /// Confirms only Slack's own HTTPS hosts on port 443 pass production URL validation.
    #[test]
    fn slack_host_validation_blocks_lookalikes_http_and_ports() {
        assert!(validate_slack_file_url("https://files.slack.com/files-pri/T1-F1/doc.pdf", &[]).is_ok());
        assert!(validate_slack_file_url("https://files-origin.slack-files.com/abc", &[]).is_ok());
        assert!(validate_slack_file_url("https://a.slack-edge.com/img.png", &[]).is_ok());
        assert!(validate_slack_file_url("https://i.slack-imgs.com/img.png", &[]).is_ok());

        for bad in [
            "http://files.slack.com/doc.pdf",
            "https://files.slack.com:8443/doc.pdf",
            "https://evilslack.com/doc.pdf",
            "https://slack.com.evil.example/doc.pdf",
            "https://user:pass@files.slack.com/doc.pdf",
            "https://127.0.0.1/doc.pdf",
            "https://169.254.169.254/latest/meta-data/",
            "https://example.com/file.png",
        ] {
            assert_eq!(validate_slack_file_url(bad, &[]), Err(SlackDownloadError::DisallowedHost), "must reject {bad}");
        }
    }
}
