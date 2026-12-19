//! Health checks, graceful draining, and request-ID HTTP tracing.
//!
//! Keeping operations plumbing in one module keeps [`crate::app`], [`crate::gateway`], and
//! [`crate::rpc`] small and lets integration tests exercise the exact same shutdown flow as
//! `main.rs`.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::header::{HeaderName, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot, watch};
use tokio::time;
use tracing::Instrument as _;
use uuid::Uuid;

use crate::App;
use crate::config::Config;

/// Response and optional inbound correlation header carrying a request's unique ID.
pub const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-request-id");

/// Default wait in seconds between marking readiness failed and stopping the listener.
pub const DEFAULT_DRAIN_WAIT_SECS: u64 = 5;

/// Default hard deadline in seconds to finish in-flight requests, gateways, and workers.
pub const DEFAULT_DRAIN_TIMEOUT_SECS: u64 = 30;

/// Default window in seconds over which open gateway connections are told to reconnect with jitter.
pub const DEFAULT_GATEWAY_DRAIN_JITTER_SECS: u64 = 5;

/// Default timeout in seconds for the database check in `/readyz` and `/health`.
pub const DEFAULT_READINESS_TIMEOUT_SECS: u64 = 2;

/// Maximum accepted length for a caller-supplied `x-request-id` header value.
const MAX_REQUEST_ID_LEN: usize = 128;

/// Timings for readiness probes and graceful shutdown.
#[derive(Clone, Copy, Debug)]
pub struct DrainConfig {
    /// Short wait after readiness turns `503` so load balancers stop routing new traffic here.
    pub drain_wait: Duration,
    /// Hard deadline after the listener stops accepting to finish in-flight calls and workers.
    pub drain_timeout: Duration,
    /// Maximum random delay before an open gateway connection sends its reconnect close frame.
    pub gateway_drain_jitter: Duration,
    /// Timeout for the database probe performed by `/readyz` and `/health`.
    pub readiness_timeout: Duration,
}

impl Default for DrainConfig {
    fn default() -> Self {
        Self {
            drain_wait: Duration::from_secs(DEFAULT_DRAIN_WAIT_SECS),
            drain_timeout: Duration::from_secs(DEFAULT_DRAIN_TIMEOUT_SECS),
            gateway_drain_jitter: Duration::from_secs(DEFAULT_GATEWAY_DRAIN_JITTER_SECS),
            readiness_timeout: Duration::from_secs(DEFAULT_READINESS_TIMEOUT_SECS),
        }
    }
}

impl DrainConfig {
    /// Builds drain and readiness timings from server [`Config`].
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            drain_wait: Duration::from_secs(config.drain_wait_secs),
            drain_timeout: Duration::from_secs(config.drain_timeout_secs),
            gateway_drain_jitter: Duration::from_secs(config.gateway_drain_jitter_secs),
            readiness_timeout: Duration::from_secs(config.readiness_timeout_secs),
        }
    }
}

/// Lifecycle phase of the server during startup, operation, and graceful shutdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Normal operation: readiness checks Postgres, listeners accept traffic, workers run.
    Running,
    /// Shutdown signal received: readiness fails immediately while load balancers notice.
    Draining,
    /// Listener stopped accepting; gateways close with jitter and workers stop between units of work.
    Stopping,
}

/// Coordinates graceful draining across readiness probes, listeners, gateway sockets, and workers.
#[derive(Debug)]
pub struct Drain {
    /// Configured drain wait, hard deadline, gateway jitter window, and readiness timeout.
    config: DrainConfig,
    /// Broadcast channel holding the current [`Phase`].
    phase: watch::Sender<Phase>,
    /// Number of open gateway connections still running.
    active_gateways: AtomicUsize,
    /// Number of tracked background worker loops and in-flight jobs still running.
    active_workers: AtomicUsize,
    /// Wakes [`Self::wait_idle`] whenever the last tracked gateway or worker guard drops.
    idle: Notify,
}

impl Default for Drain {
    fn default() -> Self {
        Self::new(DrainConfig::default())
    }
}

impl Drain {
    /// Creates a new drain coordinator in [`Phase::Running`].
    #[must_use]
    pub fn new(config: DrainConfig) -> Self {
        let (phase, _) = watch::channel(Phase::Running);
        Self { config, phase, active_gateways: AtomicUsize::new(0), active_workers: AtomicUsize::new(0), idle: Notify::new() }
    }

    /// Returns the configured drain and readiness timings.
    #[must_use]
    pub fn config(&self) -> DrainConfig {
        self.config
    }

    /// Returns the current lifecycle phase.
    #[must_use]
    pub fn phase(&self) -> Phase {
        *self.phase.borrow()
    }

    /// Reports whether shutdown has started (`Draining` or `Stopping`).
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.phase() != Phase::Running
    }

    /// Reports whether the server has moved past the load-balancer wait into [`Phase::Stopping`].
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        self.phase() == Phase::Stopping
    }

    /// Enters [`Phase::Draining`] so `/readyz` and `/health` fail immediately.
    ///
    /// Does not regress if the server is already in [`Phase::Stopping`].
    pub fn begin_drain(&self) {
        self.phase.send_if_modified(|current| {
            if *current == Phase::Running {
                *current = Phase::Draining;
                true
            } else {
                false
            }
        });
    }

    /// Enters [`Phase::Stopping`], stopping the listener, draining gateways, and stopping workers.
    pub fn begin_stop(&self) {
        self.phase.send_if_modified(|current| {
            if *current != Phase::Stopping {
                *current = Phase::Stopping;
                true
            } else {
                false
            }
        });
    }

    /// Resolves once the server enters [`Phase::Stopping`] (or immediately if it already has).
    pub async fn wait_stopping(&self) {
        let mut rx = self.phase.subscribe();
        let _ = rx.wait_for(|phase| *phase == Phase::Stopping).await;
    }

    /// Picks a uniform random delay within `0..=gateway_drain_jitter` so open gateway clients
    /// reconnect across the window instead of all at once.
    #[must_use]
    pub fn gateway_drain_delay(&self) -> Duration {
        let max_micros = u64::try_from(self.config.gateway_drain_jitter.as_micros()).unwrap_or(u64::MAX);
        if max_micros == 0 {
            return Duration::ZERO;
        }
        Duration::from_micros(rand::random_range(0..=max_micros))
    }

    /// Registers one active gateway connection and returns a guard that releases it on drop.
    #[must_use]
    pub fn track_gateway(self: &Arc<Self>) -> GatewayDrainGuard {
        self.active_gateways.fetch_add(1, Ordering::AcqRel);
        GatewayDrainGuard { drain: Arc::clone(self) }
    }

    /// Registers one active background worker or in-flight job and returns a guard released on drop.
    #[must_use]
    pub fn track_worker(self: &Arc<Self>) -> WorkerDrainGuard {
        self.active_workers.fetch_add(1, Ordering::AcqRel);
        WorkerDrainGuard { drain: Arc::clone(self) }
    }

    /// Returns `(active_gateways, active_workers)` for logging when a hard deadline expires.
    #[must_use]
    pub fn active_counts(&self) -> (usize, usize) {
        (self.active_gateways.load(Ordering::Acquire), self.active_workers.load(Ordering::Acquire))
    }

    /// Waits until every tracked gateway connection and background worker has exited.
    pub async fn wait_idle(&self) {
        loop {
            // Register the notification future before reading the atomic counts so a concurrent
            // final decrement between the check and `.await` cannot miss its wakeup.
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_gateways.load(Ordering::Acquire) == 0 && self.active_workers.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }

    /// Wakes [`Self::wait_idle`] if both tracked counts have reached zero.
    fn notify_if_idle(&self) {
        if self.active_gateways.load(Ordering::Acquire) == 0 && self.active_workers.load(Ordering::Acquire) == 0 {
            self.idle.notify_waiters();
        }
    }
}

/// Releases one tracked gateway connection slot when dropped.
#[derive(Debug)]
pub struct GatewayDrainGuard {
    /// Shared drain coordinator decremented on drop.
    drain: Arc<Drain>,
}

impl Drop for GatewayDrainGuard {
    fn drop(&mut self) {
        self.drain.active_gateways.fetch_sub(1, Ordering::AcqRel);
        self.drain.notify_if_idle();
    }
}

/// Releases one tracked background worker or job slot when dropped.
#[derive(Debug)]
pub struct WorkerDrainGuard {
    /// Shared drain coordinator decremented on drop.
    drain: Arc<Drain>,
}

impl Drop for WorkerDrainGuard {
    fn drop(&mut self) {
        self.drain.active_workers.fetch_sub(1, Ordering::AcqRel);
        self.drain.notify_if_idle();
    }
}

/// Runs the public listener (and optional separate metrics listener) with full graceful draining.
///
/// When `shutdown` resolves:
/// 1. Readiness immediately begins returning `503 Service Unavailable`.
/// 2. The server waits [`DrainConfig::drain_wait`] so load balancers notice and stop routing here.
/// 3. The public listener stops accepting new connections, open gateway sockets close with
///    jittered RFC 6455 `1001 Going Away` frames, in-flight API calls finish, and background
///    workers exit between units of work.
/// 4. A hard deadline of [`DrainConfig::drain_timeout`] ends anything that did not finish in time.
///
/// # Errors
///
/// Returns an error if the HTTP server fails to serve requests or panics.
pub async fn serve(
    app: App,
    listener: TcpListener,
    metrics_listener: Option<TcpListener>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let drain = Arc::clone(&app.drain);
    let drain_wait = drain.config().drain_wait;
    let drain_timeout = drain.config().drain_timeout;

    // Keep the metrics listener serving until draining completes so operators can scrape drain progress.
    let (metrics_stop_tx, metrics_task) = if let Some(metrics_listener) = metrics_listener {
        let (tx, rx) = oneshot::channel::<()>();
        let metrics_router = app.metrics_router();
        let task = tokio::spawn(async move {
            let _ = axum::serve(metrics_listener, metrics_router)
                .with_graceful_shutdown(async move {
                    let _ = rx.await;
                })
                .await;
        });
        (Some(tx), Some(task))
    } else {
        (None, None)
    };

    let stop_listener = {
        let drain = Arc::clone(&drain);
        async move { drain.wait_stopping().await }
    };
    let router = app.router().into_make_service_with_connect_info::<SocketAddr>();
    let mut http_task = tokio::spawn(async move { axum::serve(listener, router).with_graceful_shutdown(stop_listener).await });

    let result = tokio::select! {
        res = &mut http_task => {
            drain.begin_stop();
            res.context("HTTP server task failed")?.context("HTTP server stopped unexpectedly")
        }
        () = shutdown => {
            drain.begin_drain();
            let drain_wait_ms = u64::try_from(drain_wait.as_millis()).unwrap_or(u64::MAX);
            let drain_timeout_ms = u64::try_from(drain_timeout.as_millis()).unwrap_or(u64::MAX);
            tracing::info!(drain_wait_ms, drain_timeout_ms, "shutdown signal received; readiness failing");
            if !drain_wait.is_zero() {
                time::sleep(drain_wait).await;
            }
            drain.begin_stop();
            tracing::info!("listener stopping; draining in-flight calls, gateways, and workers");
            let finish_all = async {
                let http_res = http_task.await;
                drain.wait_idle().await;
                http_res
            };
            match time::timeout(drain_timeout, finish_all).await {
                Ok(Ok(Ok(()))) => {
                    tracing::info!("server drained cleanly");
                    Ok(())
                }
                Ok(Ok(Err(error))) => Err(anyhow::Error::from(error).context("HTTP server failed while draining")),
                Ok(Err(join_error)) => Err(anyhow::Error::from(join_error).context("HTTP server task panicked while draining")),
                Err(_) => {
                    let (remaining_gateways, remaining_workers) = drain.active_counts();
                    tracing::warn!(
                        remaining_gateways,
                        remaining_workers,
                        "drain deadline reached; ending remaining work"
                    );
                    Ok(())
                }
            }
        }
    };

    if let Some(tx) = metrics_stop_tx {
        let _ = tx.send(());
    }
    if let Some(task) = metrics_task {
        let _ = time::timeout(Duration::from_secs(1), task).await;
    }
    result
}

/// Registers liveness (`/livez`) and readiness (`/readyz`, `/health`) routes on the public router.
pub fn health_routes() -> Router<App> {
    Router::new().route("/livez", get(livez)).route("/readyz", get(readyz)).route("/health", get(readyz))
}

/// `GET /livez`: reports that the server process is responsive without touching Postgres.
async fn livez() -> &'static str {
    "ok"
}

/// `GET /readyz` (and `/health`): reports whether the server can accept traffic right now.
///
/// Fails immediately once draining starts, and checks Postgres with a short timeout otherwise.
async fn readyz(State(app): State<App>) -> Response {
    if app.drain.is_draining() {
        return (StatusCode::SERVICE_UNAVAILABLE, "draining").into_response();
    }
    let timeout = app.drain.config().readiness_timeout;
    let check = async {
        let started = Instant::now();
        let mut conn = app.db.acquire().await?;
        app.metrics.observe_db_pool_acquire(started.elapsed());
        sqlx::query("select 1").execute(&mut *conn).await?;
        Ok::<(), sqlx::Error>(())
    };
    match time::timeout(timeout, check).await {
        Ok(Ok(())) => (StatusCode::OK, "ok").into_response(),
        Ok(Err(error)) => {
            tracing::warn!(%error, "readiness database check failed");
            (StatusCode::SERVICE_UNAVAILABLE, "not ready").into_response()
        }
        Err(_) => {
            let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
            tracing::warn!(timeout_ms, "readiness database check timed out");
            (StatusCode::SERVICE_UNAVAILABLE, "not ready").into_response()
        }
    }
}

/// Middleware that assigns a request ID, wraps the request in a tracing span, and returns
/// `x-request-id` in the response headers.
///
/// Uses Axum's [`MatchedPath`] template rather than the raw URI so query parameters, file IDs,
/// and tokens never appear in span fields.
pub async fn trace_request(req: Request, next: Next) -> Response {
    let request_id = request_id_from_headers(req.headers());
    let request_id_str = request_id.to_str().unwrap_or_default().to_owned();
    let method = req.method().clone();
    let route = req.extensions().get::<MatchedPath>().map_or("unmatched", MatchedPath::as_str).to_owned();

    let span = tracing::info_span!(
        "http.request",
        request_id = %request_id_str,
        http.method = %method,
        http.route = %route,
        http.status = tracing::field::Empty,
        latency_ms = tracing::field::Empty,
    );

    let started = Instant::now();
    // Instrumenting the downstream future keeps `span` active across `.await` points on any worker
    // thread without holding an entered guard across an `.await`.
    let mut response = next.run(req).instrument(span.clone()).await;
    let status = response.status().as_u16();
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    span.record("http.status", status);
    span.record("latency_ms", latency_ms);
    tracing::info!(
        parent: &span,
        http.route = %route,
        http.status = status,
        latency_ms,
        "request completed",
    );
    response.headers_mut().insert(REQUEST_ID_HEADER, request_id);
    response
}

/// Reuses a safe caller-supplied `x-request-id` header or generates a new UUIDv7.
fn request_id_from_headers(headers: &HeaderMap) -> HeaderValue {
    if let Some(value) = headers.get(&REQUEST_ID_HEADER)
        && let Ok(text) = value.to_str()
        && is_safe_request_id(text)
    {
        return value.clone();
    }
    let generated = Uuid::now_v7().to_string();
    HeaderValue::from_str(&generated).expect("UUIDv7 hyphenated text is always a valid ASCII HTTP header value")
}

/// Returns `true` when `value` is a short, safe ASCII correlation identifier (`[A-Za-z0-9._-]`).
fn is_safe_request_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_REQUEST_ID_LEN
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    //! Unit tests for request-ID validation, webhook log redaction, and drain phase transitions.

    use std::io;
    use std::sync::Mutex;

    use axum::middleware;
    use axum::routing::post;

    use super::*;

    /// In-memory `MakeWriter` capturing formatted tracing lines for span-redaction assertions.
    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl io::Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuffer {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Verifies that `trace_request` uses the route template rather than raw URIs, so neither a
    /// webhook secret nor a query string ever reaches logs on matched or unmatched routes.
    #[tokio::test]
    async fn trace_request_hides_webhook_secrets_and_query_strings() {
        let secret = "rvw_super_secret_value";
        let hook_id = "019ae000-0000-7000-8000-000000000001";
        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(buffer.clone()).finish();
        // `axum::serve` answers each connection in a task of its own, which doesn't inherit a
        // subscriber from the task that started it. This test's runtime has one thread, so a
        // default for the thread reaches all of them. It lasts until the guard drops.
        let _logs = tracing::subscriber::set_default(subscriber);

        let router = Router::new()
            .route(
                "/hooks/{id}/{secret}",
                post(|| async {
                    tracing::info!("handled webhook request");
                    "ok"
                }),
            )
            .layer(middleware::from_fn(trace_request));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = stop_rx.await;
                })
                .await;
        });

        let client = reqwest::Client::new();
        let matched = client.post(format!("http://{addr}/hooks/{hook_id}/{secret}?token=leak")).send().await.unwrap();
        assert_eq!(matched.status(), StatusCode::OK);
        assert!(matched.headers().contains_key(&REQUEST_ID_HEADER));

        let unmatched = client.post(format!("http://{addr}/hooks/{hook_id}/{secret}/extra?token=leak")).send().await.unwrap();
        assert_eq!(unmatched.status(), StatusCode::NOT_FOUND);
        assert!(unmatched.headers().contains_key(&REQUEST_ID_HEADER));

        let _ = stop_tx.send(());
        server.await.unwrap();

        let logged = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("request completed"), "expected completion event in log: {logged}");
        assert!(logged.contains("/hooks/{id}/{secret}"), "expected route template in log: {logged}");
        assert!(logged.contains("http.route=\"unmatched\""), "expected unmatched route in log: {logged}");
        assert!(logged.contains("http.status=200"), "expected 200 status in log: {logged}");
        assert!(logged.contains("http.status=404"), "expected 404 status in log: {logged}");
        assert!(logged.contains("latency_ms="), "expected latency_ms in log: {logged}");
        assert!(!logged.contains(secret), "request span leaked webhook secret: {logged}");
        assert!(!logged.contains(hook_id), "request span leaked webhook ID: {logged}");
        assert!(!logged.contains("leak"), "request span leaked query string: {logged}");
    }

    /// Verifies safe caller request IDs are reused while unsafe or empty ones are replaced.
    #[test]
    fn request_id_validation_reuses_safe_ids_and_replaces_unsafe_ones() {
        let mut headers = HeaderMap::new();
        headers.insert(REQUEST_ID_HEADER, HeaderValue::from_static("req_123-abc.9"));
        assert_eq!(request_id_from_headers(&headers).to_str().unwrap(), "req_123-abc.9");

        headers.insert(REQUEST_ID_HEADER, HeaderValue::from_static("bad value with spaces"));
        let replaced = request_id_from_headers(&headers);
        let text = replaced.to_str().unwrap();
        assert_ne!(text, "bad value with spaces");
        assert!(Uuid::parse_str(text).is_ok());
    }

    /// Verifies drain phases advance monotonically and `wait_idle` unblocks once guards drop.
    #[tokio::test]
    async fn drain_phases_and_idle_tracking() {
        let drain = Arc::new(Drain::new(DrainConfig {
            drain_wait: Duration::ZERO,
            drain_timeout: Duration::from_secs(1),
            gateway_drain_jitter: Duration::from_millis(25),
            readiness_timeout: Duration::from_secs(1),
        }));
        assert!(!drain.is_draining());
        assert!(!drain.is_stopping());

        let gw = drain.track_gateway();
        let worker = drain.track_worker();
        assert_eq!(drain.active_counts(), (1, 1));

        drain.begin_drain();
        assert!(drain.is_draining());
        assert!(!drain.is_stopping());

        drain.begin_stop();
        assert!(drain.is_draining());
        assert!(drain.is_stopping());
        // Calling `begin_drain` after `begin_stop` must not regress the phase.
        drain.begin_drain();
        assert!(drain.is_stopping());

        let delay = drain.gateway_drain_delay();
        assert!(delay <= Duration::from_millis(25));

        let idle_drain = Arc::clone(&drain);
        let waiter = tokio::spawn(async move {
            idle_drain.wait_idle().await;
        });
        drop(gw);
        drop(worker);
        time::timeout(Duration::from_secs(1), waiter).await.unwrap().unwrap();
        assert_eq!(drain.active_counts(), (0, 0));
    }
}
