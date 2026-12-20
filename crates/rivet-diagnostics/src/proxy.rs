//! A fixed-destination HTTP/1 reverse proxy. Bodies stay under Hyper's backpressure.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use http_body::{Body as HttpBody, Frame, SizeHint};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;

use crate::capture::{Monitor, Record};
use crate::gateway;
use crate::labels::{METHODS, known};

/// All connections use the same pool and the same loopback destination.
#[derive(Clone)]
struct Proxy {
    /// No redirects or proxy discovery.
    client: Client<HttpConnector, Body>,
    /// Fixed by the developer before serving any traffic.
    server: SocketAddr,
    /// Shared measurements.
    monitor: Monitor,
}

/// Builds a router for the validated loopback listener.
pub fn router(server: SocketAddr, monitor: Monitor) -> Router {
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(Duration::from_secs(5)));
    connector.set_nodelay(true);
    let client = Client::builder(TokioExecutor::new()).build(connector);
    Router::new().fallback(forward).with_state(Proxy { client, server, monitor })
}

/// Reduces URLs to public protocol names. Query strings and IDs never reach the history.
pub(crate) fn route(path: &str) -> &'static str {
    match path {
        "/health" => "health",
        "/gateway" => "gateway",
        p if p.starts_with("/links/images/") => "links.image",
        "/files" => "files.upload",
        p if p.starts_with("/files/") && p.ends_with("/thumbnail") => "files.thumbnail",
        p if p.starts_with("/files/") => "files.download",
        p => p.strip_prefix("/api/").and_then(|name| known(METHODS, name)).unwrap_or("Unknown route"),
    }
}

/// Removes connection-specific headers, including any nominated by Connection.
fn clean(headers: &mut HeaderMap, upgrade: bool) {
    let named: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|v| v.trim().to_owned())
        .collect();
    for name in named {
        headers.remove(name);
    }
    for key in [
        "connection",
        "proxy-connection",
        "keep-alive",
        "transfer-encoding",
        "upgrade",
        "te",
        "trailer",
        "proxy-authorization",
        "proxy-authenticate",
    ] {
        headers.remove(key);
    }
    if upgrade {
        headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    }
}

/// Relays successful and refused handshakes just like ordinary HTTP requests.
async fn forward(State(proxy): State<Proxy>, mut req: Request) -> Response {
    let id = {
        let mut c = proxy.monitor.lock();
        c.next += 1;
        c.active += 1;
        c.next
    };
    let kind = match *req.method() {
        Method::GET => "GET",
        Method::POST => "POST",
        Method::HEAD => "HEAD",
        _ => "Other",
    };
    let trace = req.headers().get("x-request-id").and_then(|v| crate::labels::trace_id(v.to_str().ok()?));
    let scope = req.headers_mut().remove("x-rivet-diagnostic-scope").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    let mut exchange = Exchange {
        start: Instant::now(),
        monitor: proxy.monitor.clone(),
        sent: Arc::default(),
        row: Record {
            at_ms: proxy.monitor.now(),
            trace,
            connection: Some(id),
            kind,
            name: route(req.uri().path()),
            problem: true,
            ..Record::default()
        },
    };
    {
        let mut capture = proxy.monitor.lock();
        if capture.pending.len() < crate::capture::LIMIT {
            capture.pending.insert(id, exchange.row);
        }
    }
    let cuts = proxy.monitor.cuts.subscribe();
    let (delay, rule, error) = proxy.monitor.conditions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).next(exchange.row.name);
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    if let Some(status) = error {
        exchange.row.kind = "Simulated failure";
        return exchange.fail(StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE));
    }
    let Some(path) = req.uri().path_and_query().cloned().filter(|p| p.path().starts_with('/')) else {
        return exchange.fail(StatusCode::BAD_REQUEST);
    };
    if req.method() == Method::CONNECT {
        return exchange.fail(StatusCode::METHOD_NOT_ALLOWED);
    }
    let Ok(uri) = Uri::builder().scheme("http").authority(proxy.server.to_string()).path_and_query(path).build() else {
        return exchange.fail(StatusCode::BAD_REQUEST);
    };
    let upgrade = req.uri().path() == "/gateway"
        && req.headers().get(header::UPGRADE).is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let client = upgrade.then(|| hyper::upgrade::on(&mut req));
    *req.uri_mut() = uri;
    clean(req.headers_mut(), upgrade);
    req.headers_mut().remove(header::HOST);
    req.headers_mut().remove("x-forwarded-for");
    let request = req.map(|body| {
        Body::new(Meter { id, rule, waiting: None, body, monitor: proxy.monitor.clone(), sent: exchange.sent.clone(), response: None })
    });
    let Ok(mut response) = proxy.client.request(request).await else {
        return exchange.fail(StatusCode::BAD_GATEWAY);
    };
    exchange.row.headers_us = Some(exchange.start.elapsed().as_micros() as u64);
    exchange.row.status = Some(response.status().as_u16());
    exchange.row.up = exchange.sent.load(Ordering::Relaxed);
    if let Some(row) = proxy.monitor.lock().pending.get_mut(&id) {
        row.headers_us = exchange.row.headers_us;
        row.status = exchange.row.status;
    }
    let switching = response.status() == StatusCode::SWITCHING_PROTOCOLS;
    if switching {
        let Some(client) = client else { return exchange.fail(StatusCode::BAD_GATEWAY) };
        tokio::spawn(gateway::tunnel(client, hyper::upgrade::on(&mut response), proxy.monitor.clone(), id, scope, cuts));
    }
    clean(response.headers_mut(), switching);
    exchange.row.problem = response.status().is_client_error() || response.status().is_server_error();
    response.map(|body| {
        Body::new(Meter {
            id,
            rule,
            waiting: None,
            body: Body::new(body),
            monitor: proxy.monitor,
            sent: exchange.sent.clone(),
            response: Some(exchange),
        })
    })
}

/// Moves from the handler into the response body so cancellation also finishes the trace.
struct Exchange {
    /// Time before contacting the server.
    start: Instant,
    /// Destination of the final row.
    monitor: Monitor,
    /// Hyper may poll the upload from another task.
    sent: Arc<AtomicU64>,
    /// Metadata filled in as headers and body arrive.
    row: Record,
}

impl Exchange {
    /// Keeps the status from the headers when the rest of the response fails.
    fn interrupted(&mut self) {
        self.row.problem = true;
        self.row.kind = "Partial";
    }

    /// Returns an empty failure without leaking the underlying transport error.
    fn fail(mut self, status: StatusCode) -> Response {
        self.row.status = Some(status.as_u16());
        status.into_response()
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.row.up = self.sent.load(Ordering::Relaxed);
        self.row.elapsed_us = Some(self.start.elapsed().as_micros() as u64);
        self.row.at_ms = self.monitor.now();
        let mut c = self.monitor.lock();
        c.active -= 1;
        if let Some(id) = self.row.connection {
            c.pending.remove(&id);
        }
        c.push(self.row);
    }
}

/// Counts data frames without reading ahead, changing length hints or swallowing trailers.
struct Meter {
    /// Index of the matching in-flight row.
    id: u64,
    /// Rule active at dispatch.
    rule: crate::conditions::Rule,
    /// One paced frame, kept until the transfer timer expires.
    waiting: Option<(Pin<Box<tokio::time::Sleep>>, Frame<Bytes>)>,
    /// Original body.
    body: Body,
    /// Running traffic counters.
    monitor: Monitor,
    /// Upload count shared with the response.
    sent: Arc<AtomicU64>,
    /// Only the download owns the final trace.
    response: Option<Exchange>,
}

impl HttpBody for Meter {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if let Some((timer, _)) = &mut self.waiting {
            std::task::ready!(timer.as_mut().poll(cx));
            return Poll::Ready(self.waiting.take().map(|(_, chunk)| Ok(chunk)));
        }
        let frame = Pin::new(&mut self.body).poll_frame(cx);
        // A terminal error can also set is_end_stream, so Drop alone cannot detect it.
        if let Poll::Ready(Some(Err(_))) = &frame
            && let Some(exchange) = &mut self.response
        {
            exchange.interrupted();
        }
        if let Poll::Ready(Some(Ok(data))) = &frame
            && let Some(bytes) = data.data_ref()
        {
            let n = bytes.len() as u64;
            if let Some(exchange) = &mut self.response {
                exchange.row.down += n;
                let mut c = self.monitor.lock();
                c.down += n;
                if let Some(row) = c.pending.get_mut(&self.id) {
                    row.down += n;
                }
            } else {
                self.sent.fetch_add(n, Ordering::Relaxed);
                let mut c = self.monitor.lock();
                c.up += n;
                if let Some(row) = c.pending.get_mut(&self.id) {
                    row.up += n;
                }
            }
            let delay = self.rule.pace(bytes.len());
            if !delay.is_zero()
                && let Poll::Ready(Some(Ok(chunk))) = frame
            {
                self.waiting = Some((Box::pin(tokio::time::sleep(delay)), chunk));
                return self.poll_frame(cx);
            }
        }
        frame
    }

    fn size_hint(&self) -> SizeHint {
        let remaining = self.body.size_hint();
        let Some(bytes) = self.waiting.as_ref().and_then(|(_, frame)| frame.data_ref()) else {
            return remaining;
        };
        // The inner body has already consumed the frame. Its consumer still expects those bytes.
        let buffered = bytes.len() as u64;
        let mut hint = SizeHint::new();
        hint.set_lower(remaining.lower().saturating_add(buffered));
        if let Some(upper) = remaining.upper().and_then(|n| n.checked_add(buffered)) {
            hint.set_upper(upper);
        }
        hint
    }
    fn is_end_stream(&self) -> bool {
        self.waiting.is_none() && self.body.is_end_stream()
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        if !self.is_end_stream()
            && let Some(exchange) = &mut self.response
        {
            exchange.interrupted();
        }
    }
}

#[cfg(test)]
mod tests {
    use axum::extract::WebSocketUpgrade;
    use axum::extract::ws::Message;
    use axum::routing::{get, post};
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    use super::*;
    use crate::capture::Source;

    /// A paced final frame remains part of the body until the consumer receives it.
    #[tokio::test]
    async fn paced_body_keeps_its_exact_length_while_waiting() {
        let mut meter = Meter {
            id: 0,
            rule: crate::conditions::Rule { rate: 1, ..Default::default() },
            waiting: None,
            body: Body::from(vec![0_u8; 32]),
            monitor: Monitor::new(),
            sent: Arc::default(),
            response: None,
        };
        assert_eq!(meter.size_hint().exact(), Some(32));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(Pin::new(&mut meter).poll_frame(&mut cx).is_pending());
        assert!(!meter.is_end_stream());
        assert_eq!(meter.size_hint().exact(), Some(32));
        let frame = std::future::poll_fn(|cx| Pin::new(&mut meter).poll_frame(cx)).await.unwrap().unwrap();
        assert_eq!(frame.into_data().unwrap().len(), 32);
        assert!(meter.is_end_stream());
        assert_eq!(meter.size_hint().exact(), Some(0));
    }

    /// A body can have no more frames left because the last frame was an error.
    struct BrokenDownload {
        /// True after the consumer has received the error.
        ended: bool,
    }

    impl HttpBody for BrokenDownload {
        type Data = Bytes;
        type Error = std::io::Error;

        fn poll_frame(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
            if self.ended {
                return Poll::Ready(None);
            }
            self.ended = true;
            Poll::Ready(Some(Err(std::io::ErrorKind::UnexpectedEof.into())))
        }

        fn is_end_stream(&self) -> bool {
            self.ended
        }
    }

    /// An error after the headers must appear in Problems even when the body reports completion.
    #[tokio::test]
    async fn terminal_body_error_marks_a_successful_status_as_partial() {
        let monitor = Monitor::new();
        monitor.lock().active = 1;
        let exchange = Exchange {
            start: Instant::now(),
            monitor: monitor.clone(),
            sent: Arc::default(),
            row: Record { status: Some(200), headers_us: Some(1), ..Record::default() },
        };
        let meter = Meter {
            id: 0,
            rule: Default::default(),
            waiting: None,
            body: Body::new(BrokenDownload { ended: false }),
            monitor: monitor.clone(),
            sent: exchange.sent.clone(),
            response: Some(exchange),
        };
        assert!(axum::body::to_bytes(Body::new(meter), 1024).await.is_err());
        let capture = monitor.lock();
        let row = capture.records[0];
        assert_eq!(row.status, Some(200));
        assert!(row.problem);
        assert_eq!(row.kind, "Partial");
        assert_eq!(capture.active, 0);
    }

    /// Gives each test a fresh real TCP listener.
    async fn serve(app: Router) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr
    }

    #[tokio::test]
    async fn uploads_and_downloads_stream_without_exposing_dynamic_values() {
        let monitor = Monitor::new();
        let upstream = serve(Router::new().route(
            "/files",
            post(|req: Request| async move {
                assert_eq!(req.uri().query(), Some("marker=private"));
                assert_eq!(req.headers()["rivet-workspace"], "private");
                assert!(!req.headers().contains_key("x-forwarded-for"));
                (StatusCode::PARTIAL_CONTENT, [("x-response", "private")], req.into_body())
            }),
        ))
        .await;
        let proxy = serve(router(upstream, monitor.clone())).await;
        let payload = vec![42; 3_000_000];
        let response = reqwest::Client::new()
            .post(format!("http://{proxy}/files?marker=private"))
            .header("rivet-workspace", "private")
            .header("x-forwarded-for", "private")
            .body(payload.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()["x-response"], "private");
        assert!(response.bytes().await.unwrap() == payload);
        let c = monitor.lock();
        assert_eq!((c.active, c.up, c.down), (0, 3_000_000, 3_000_000));
        let r = c.records[0];
        assert_eq!((r.name, r.up, r.down), ("files.upload", c.up, c.down));
        assert!(!r.problem);
        assert!(r.elapsed_us >= r.headers_us);
        assert!(!serde_json::to_string(&*c).unwrap().contains("private"));
    }

    #[tokio::test]
    async fn refused_handshake_keeps_its_status_and_body() {
        let monitor = Monitor::new();
        let server = serve(Router::new().route("/gateway", get(|| async { (StatusCode::FORBIDDEN, "refused") }))).await;
        let proxy = serve(router(server, monitor.clone())).await;
        let result = tokio_tungstenite::connect_async(format!("ws://{proxy}/gateway")).await;
        let Err(tungstenite::Error::Http(response)) = result else { panic!("expected an HTTP refusal") };
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.body().as_deref(), Some(b"refused".as_slice()));
        assert!(monitor.lock().records[0].problem);
    }

    #[tokio::test]
    async fn gateway_preserves_both_directions_and_correlates_the_handshake() {
        let monitor = Monitor::new();
        let upstream = serve(Router::new().route(
            "/gateway",
            get(|headers: HeaderMap, ws: WebSocketUpgrade| async move {
                assert_eq!(headers["rivet-workspace"], "private");
                ws.on_upgrade(|mut socket| async move {
                    let Some(Ok(Message::Text(hello))) = socket.recv().await else { panic!("missing hello") };
                    assert_eq!(hello.as_str(), r#"{"type":"hello","seq":4}"#);
                    socket
                        .send(Message::Text(r#"{"type":"event","seq":5,"event":{"type":"member_updated","extra":"private"}}"#.into()))
                        .await
                        .unwrap();
                    socket.send(Message::Binary(vec![1, 2, 3].into())).await.unwrap();
                })
            }),
        ))
        .await;
        let proxy = serve(router(upstream, monitor.clone())).await;
        let mut req = format!("ws://{proxy}/gateway").into_client_request().unwrap();
        req.headers_mut().insert("rivet-workspace", HeaderValue::from_static("private"));
        let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
        let hello = r#"{"type":"hello","seq":4}"#;
        ws.send(tungstenite::Message::text(hello)).await.unwrap();
        let event = ws.next().await.unwrap().unwrap();
        assert!(event.to_text().unwrap().contains("private"));
        assert_eq!(ws.next().await.unwrap().unwrap().into_data().as_ref(), &[1, 2, 3]);
        let capture = monitor.lock();
        assert_eq!((capture.up, capture.down), (hello.len() as u64, event.len() as u64 + 3));
        assert!(capture.records.iter().any(|r| r.status == Some(101)));
        assert!(capture.records.iter().any(|r| r.name == "hello" && r.seq == Some(4)));
        assert!(capture.records.iter().any(|r| r.source == Source::Gateway && r.name == "member_updated" && r.seq == Some(5)));
        assert!(capture.records.iter().all(|r| r.connection == Some(1)));
        assert!(!serde_json::to_string(&*capture).unwrap().contains("private"));
    }

    /// A held request stays visible and cancellation cannot leave a phantom exchange.
    #[tokio::test]
    async fn outstanding_and_targeted_failures_use_the_live_proxy() {
        let monitor = Monitor::new();
        let entered = Arc::new(tokio::sync::Notify::new());
        let started = entered.clone();
        let release = Arc::new(tokio::sync::Notify::new());
        let gate = release.clone();
        let server = serve(Router::new().route(
            "/api/canvases.sync",
            post(move || async move {
                started.notify_one();
                gate.notified().await;
                StatusCode::NO_CONTENT
            }),
        ))
        .await;
        let proxy = serve(router(server, monitor.clone())).await;
        let client = reqwest::Client::new();
        let url = format!("http://{proxy}/api/canvases.sync");
        let task = tokio::spawn(client.post(&url).header("x-request-id", "rivet-diag-73").send());
        tokio::time::timeout(Duration::from_secs(5), entered.notified()).await.unwrap();
        let pending = monitor.snapshot().outstanding().next().unwrap();
        assert_eq!((pending.name, pending.trace, pending.status), ("canvases.sync", Some(73), None));
        release.notify_one();
        assert_eq!(task.await.unwrap().unwrap().status(), StatusCode::NO_CONTENT);
        assert!(monitor.lock().pending.is_empty());
        monitor.configure(crate::conditions::Rule::parse("method=canvases.sync status=429").unwrap());
        let answer = tokio::time::timeout(Duration::from_secs(5), client.post(url).send()).await.unwrap().unwrap();
        assert_eq!(answer.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(monitor.lock().pending.is_empty());
    }

    /// A cut interrupts an already-open tunnel while leaving unrelated requests alone.
    #[tokio::test]
    async fn gateway_only_cuts_the_live_socket() {
        let monitor = Monitor::new();
        let upstream = serve(Router::new().route("/health", get(|| async { "ok" })).route(
            "/gateway",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket| async move {
                    let _ = socket.recv().await;
                })
            }),
        ))
        .await;
        let proxy = serve(router(upstream, monitor.clone())).await;
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{proxy}/gateway")).await.unwrap();
        monitor.configure(crate::conditions::Rule::parse("Gateway only").unwrap());
        assert!(!matches!(tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap(), Some(Ok(_))));
        assert_eq!(reqwest::get(format!("http://{proxy}/health")).await.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn unavailable_server_returns_a_sanitized_failure() {
        let addr = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let monitor = Monitor::new();
        let proxy = serve(router(addr, monitor.clone())).await;
        let response = reqwest::get(format!("http://{proxy}/api/private")).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(response.bytes().await.unwrap().is_empty());
        assert_eq!(monitor.lock().records[0].name, "Unknown route");
    }
}
