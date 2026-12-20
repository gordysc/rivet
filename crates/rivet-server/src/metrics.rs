//! Prometheus metrics in the text exposition format, served on a separate listener.
//!
//! All metric labels come from compile-time bounded sets: registered RPC method names (`&'static str`),
//! fixed outcome variants, database pool states, and fixed background worker names. Raw request
//! paths, workspace IDs, member IDs, channel IDs, emails, tokens, and message text never enter any
//! label.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rivet_core::ErrorCode;
use sqlx::PgPool;

use crate::App;

/// Content-Type for Prometheus text exposition format version 0.0.4.
const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Upper bucket boundaries (in seconds) for API request duration histograms.
const API_DURATION_BUCKETS: [f64; 11] = [0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];

/// Upper bucket boundaries (in seconds) for database pool connection acquire wait histograms.
const DB_ACQUIRE_BUCKETS: [f64; 14] = [0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0];

/// Bounded outcome label for API calls, matching [`ErrorCode`] plus success.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Outcome {
    /// The API method returned a successful JSON response.
    Ok,
    /// The caller sent invalid JSON, a disallowed field value, or an oversized body.
    Invalid,
    /// Authentication was missing, expired, or rejected.
    Unauthenticated,
    /// The authenticated caller lacks permission for the target resource.
    Forbidden,
    /// The target resource does not exist or is hidden from the caller.
    NotFound,
    /// The request conflicted with existing state.
    Conflict,
    /// The caller exceeded a rate limit.
    RateLimited,
    /// An unexpected server or database error occurred.
    Internal,
}

impl Outcome {
    /// Converts a wire [`ErrorCode`] into its bounded metric label variant.
    #[must_use]
    pub fn from_error_code(code: ErrorCode) -> Self {
        match code {
            ErrorCode::Invalid => Self::Invalid,
            ErrorCode::Unauthenticated => Self::Unauthenticated,
            ErrorCode::Forbidden => Self::Forbidden,
            ErrorCode::NotFound => Self::NotFound,
            ErrorCode::Conflict => Self::Conflict,
            ErrorCode::RateLimited => Self::RateLimited,
            _ => Self::Internal,
        }
    }

    /// Stable lowercase Prometheus label value for this outcome.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Invalid => "invalid",
            Self::Unauthenticated => "unauthenticated",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::RateLimited => "rate_limited",
            Self::Internal => "internal",
        }
    }
}

/// Bounded identifier for each server background worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Worker {
    /// Sweeps unshared uploads (outside forwards and scheduled messages) and retries queued
    /// `storage_deletions` for files, thumbnails, and custom emoji.
    FilesSweep = 0,
    /// Decodes and stores thumbnails for uploaded images and notifies owning and forwarded messages.
    Thumbnails = 1,
    /// Clears member statuses whose expiry timestamp has passed.
    StatusExpiry = 2,
    /// Fires due personal reminders.
    RemindersDue = 3,
    /// Fires due saved-item notifications.
    SavedDue = 4,
    /// Delivers due scheduled messages.
    ScheduledMessages = 5,
    /// Fetches external link preview metadata for queued jobs.
    LinkPreviews = 6,
    /// Sweeps expired link preview cache rows and orphaned preview images.
    LinkPreviewSweep = 7,
    /// Refreshes `seen_at` heartbeats for open gateway connections on this server.
    PresenceRefresh = 8,
    /// Sweeps stale gateway connection rows and finishes expired presence grace periods.
    PresenceSweep = 9,
    /// Starts and ends due scheduled statuses.
    ScheduledStatuses = 10,
    /// Removes messages older than workspace or channel retention policies.
    MessageRetention = 11,
    /// Removes preserved messages and files once their last covering legal hold is released.
    ReleasedHolds = 12,
    /// Trims gateway events older than the configured event log window.
    EventLogTrim = 13,
    /// Removes expired single sign-on attempts and one-time sign-in codes.
    SsoSweep = 14,
    /// Ingests workspace events for subscribed apps and delivers signed HTTPS callbacks.
    AppEvents = 15,
    /// Builds queued workspace data exports into Slack-format ZIP archives.
    WorkspaceExports = 16,
    /// Expires finished workspace exports and prunes expired download links.
    ExportsSweep = 17,
    /// Imports uploaded Slack export archives into workspaces in resumable batches.
    WorkspaceImports = 18,
}

impl Worker {
    /// Every background worker in fixed display order.
    const ALL: [Self; 19] = [
        Self::FilesSweep,
        Self::Thumbnails,
        Self::StatusExpiry,
        Self::RemindersDue,
        Self::SavedDue,
        Self::ScheduledMessages,
        Self::LinkPreviews,
        Self::LinkPreviewSweep,
        Self::PresenceRefresh,
        Self::PresenceSweep,
        Self::ScheduledStatuses,
        Self::MessageRetention,
        Self::ReleasedHolds,
        Self::EventLogTrim,
        Self::SsoSweep,
        Self::AppEvents,
        Self::WorkspaceExports,
        Self::ExportsSweep,
        Self::WorkspaceImports,
    ];

    /// Stable lowercase Prometheus label value for this worker.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FilesSweep => "files_sweep",
            Self::Thumbnails => "thumbnails",
            Self::StatusExpiry => "status_expiry",
            Self::RemindersDue => "reminders_due",
            Self::SavedDue => "saved_due",
            Self::ScheduledMessages => "scheduled_messages",
            Self::LinkPreviews => "link_previews",
            Self::LinkPreviewSweep => "link_preview_sweep",
            Self::PresenceRefresh => "presence_refresh",
            Self::PresenceSweep => "presence_sweep",
            Self::ScheduledStatuses => "scheduled_statuses",
            Self::MessageRetention => "message_retention",
            Self::ReleasedHolds => "released_holds",
            Self::EventLogTrim => "event_log_trim",
            Self::SsoSweep => "sso_sweep",
            Self::AppEvents => "app_events",
            Self::WorkspaceExports => "workspace_exports",
            Self::ExportsSweep => "exports_sweep",
            Self::WorkspaceImports => "workspace_imports",
        }
    }

    /// Whether this worker reports an indexed oldest-due-work age gauge.
    const fn tracks_due_age(self) -> bool {
        matches!(
            self,
            Self::FilesSweep
                | Self::StatusExpiry
                | Self::RemindersDue
                | Self::SavedDue
                | Self::ScheduledMessages
                | Self::LinkPreviews
                | Self::PresenceSweep
                | Self::ScheduledStatuses
                | Self::EventLogTrim
                | Self::AppEvents
                | Self::WorkspaceExports
                | Self::ExportsSweep
                | Self::WorkspaceImports
        )
    }
}

/// Lock-free fixed-bucket histogram storing counts per finite bucket plus overflow, total count,
/// and total duration in microseconds.
///
/// Storing microseconds in `AtomicU64` avoids float CAS loops and holds over 500,000 years of
/// cumulative latency without overflowing.
#[derive(Debug)]
struct Histogram<const N: usize> {
    /// Non-cumulative observation counts for each finite upper bound; cumulative sums are computed
    /// when rendering so recording touches only one bucket atomic.
    buckets: [AtomicU64; N],
    /// Count of observations greater than the largest finite bucket boundary.
    overflow: AtomicU64,
    /// Total number of observations recorded across all buckets.
    count: AtomicU64,
    /// Sum of all recorded durations in whole microseconds.
    sum_micros: AtomicU64,
}

impl<const N: usize> Default for Histogram<N> {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            overflow: AtomicU64::new(0),
            count: AtomicU64::new(0),
            sum_micros: AtomicU64::new(0),
        }
    }
}

impl<const N: usize> Histogram<N> {
    /// Records one duration observation against `bounds`.
    fn observe(&self, bounds: &[f64; N], duration: Duration) {
        let secs = duration.as_secs_f64();
        let micros = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        // Relaxed ordering is sufficient because counters are independent and Prometheus scrapes
        // read an eventually consistent snapshot.
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_micros.fetch_add(micros, Ordering::Relaxed);
        for (i, &upper) in bounds.iter().enumerate() {
            if secs <= upper {
                self.buckets[i].fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
        self.overflow.fetch_add(1, Ordering::Relaxed);
    }

    /// Reads the total number of observations recorded so far.
    fn total_count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// Appends `_bucket`, `_sum`, and `_count` lines for this histogram to `out`.
    ///
    /// When `prefix_labels` is non-empty (for example `method="channels.create",outcome="ok"`),
    /// each series includes those labels before `le`.
    fn render(&self, out: &mut String, name: &str, bounds: &[f64; N], prefix_labels: &str) {
        let mut cumulative: u64 = 0;
        for (i, &upper) in bounds.iter().enumerate() {
            cumulative = cumulative.saturating_add(self.buckets[i].load(Ordering::Relaxed));
            if prefix_labels.is_empty() {
                let _ = writeln!(out, "{name}_bucket{{le=\"{upper}\"}} {cumulative}");
            } else {
                let _ = writeln!(out, "{name}_bucket{{{prefix_labels},le=\"{upper}\"}} {cumulative}");
            }
        }
        cumulative = cumulative.saturating_add(self.overflow.load(Ordering::Relaxed));
        let sum_secs = (self.sum_micros.load(Ordering::Relaxed) as f64) / 1_000_000.0;
        let total = self.count.load(Ordering::Relaxed).max(cumulative);
        if prefix_labels.is_empty() {
            let _ = writeln!(out, "{name}_bucket{{le=\"+Inf\"}} {total}");
            let _ = writeln!(out, "{name}_sum {sum_secs:.6}");
            let _ = writeln!(out, "{name}_count {total}");
        } else {
            let _ = writeln!(out, "{name}_bucket{{{prefix_labels},le=\"+Inf\"}} {total}");
            let _ = writeln!(out, "{name}_sum{{{prefix_labels}}} {sum_secs:.6}");
            let _ = writeln!(out, "{name}_count{{{prefix_labels}}} {total}");
        }
    }
}

/// Counters and oldest-due-work gauge for a single background worker.
#[derive(Debug, Default)]
struct WorkerMetrics {
    /// Total completed or attempted worker runs.
    runs: AtomicU64,
    /// Total worker runs that returned an error.
    failures: AtomicU64,
    /// Age in milliseconds of the oldest due work observed on the last poll.
    oldest_due_age_ms: AtomicU64,
}

/// Process-wide metrics store shared across HTTP handlers, gateway sockets, and background tasks.
///
/// Wrapped in `Arc` inside [`App`] so clones are cheap and share the same atomic counters.
#[derive(Debug)]
pub struct Metrics {
    /// Per-`(method, outcome)` API latency histograms; total call counts come from each histogram's
    /// observation count. Keys are `&'static str` from registered [`rivet_core::Method::NAME`] values.
    api_calls: Mutex<HashMap<(&'static str, Outcome), Arc<Histogram<{ API_DURATION_BUCKETS.len() }>>>>,
    /// Currently open `/gateway` WebSocket connections.
    gateway_connections_open: AtomicI64,
    /// Total durable workspace events committed to Postgres by this server.
    gateway_events_published: AtomicU64,
    /// Total durable event frames successfully delivered to gateway clients by this server.
    gateway_events_delivered: AtomicU64,
    /// Total gateway clients closed because writes timed out or they fell too far behind the feed.
    gateway_slow_clients_dropped: AtomicU64,
    /// Time spent waiting to acquire a connection from the Postgres pool.
    db_pool_acquire: Histogram<{ DB_ACQUIRE_BUCKETS.len() }>,
    /// Fixed-size array indexed by [`Worker`] discriminant; avoids hashing or locking on worker ticks.
    workers: [WorkerMetrics; Worker::ALL.len()],
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl Metrics {
    /// Creates an empty metrics registry with all counters at zero.
    #[must_use]
    pub fn new() -> Self {
        Self {
            api_calls: Mutex::default(),
            gateway_connections_open: AtomicI64::new(0),
            gateway_events_published: AtomicU64::new(0),
            gateway_events_delivered: AtomicU64::new(0),
            gateway_slow_clients_dropped: AtomicU64::new(0),
            db_pool_acquire: Histogram::default(),
            workers: std::array::from_fn(|_| WorkerMetrics::default()),
        }
    }

    /// Records one completed API call for a registered `method` name and bounded `outcome`.
    pub fn record_api_call(&self, method: &'static str, outcome: Outcome, duration: Duration) {
        // Clone the `Arc` out of the mutex before observing so the lock is held only for the map lookup.
        let histogram = {
            let mut map = self.api_calls.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(map.entry((method, outcome)).or_default())
        };
        histogram.observe(&API_DURATION_BUCKETS, duration);
    }

    /// Increments open gateway connections and returns a guard that decrements the gauge on drop.
    ///
    /// Using an RAII guard guarantees panics, early returns, or task cancellations never leak the count.
    #[must_use]
    pub fn track_gateway(self: &Arc<Self>) -> GatewayMetricGuard {
        self.gateway_connections_open.fetch_add(1, Ordering::Relaxed);
        GatewayMetricGuard { metrics: Arc::clone(self) }
    }

    /// Adds `count` durable workspace events committed to Postgres.
    pub fn record_events_published(&self, count: u64) {
        if count > 0 {
            self.gateway_events_published.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Adds `count` durable event frames delivered to gateway connections.
    pub fn record_events_delivered(&self, count: u64) {
        if count > 0 {
            self.gateway_events_delivered.fetch_add(count, Ordering::Relaxed);
        }
    }

    /// Increments the counter of gateway clients dropped for being too slow.
    pub fn record_gateway_slow_client_dropped(&self) {
        self.gateway_slow_clients_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Records how long acquiring a Postgres connection from the pool took.
    pub fn observe_db_pool_acquire(&self, duration: Duration) {
        self.db_pool_acquire.observe(&DB_ACQUIRE_BUCKETS, duration);
    }

    /// Records one completed run of `worker`, incrementing its failure counter when `succeeded` is `false`.
    pub fn record_worker_run(&self, worker: Worker, succeeded: bool) {
        let entry = &self.workers[worker as usize];
        entry.runs.fetch_add(1, Ordering::Relaxed);
        if !succeeded {
            entry.failures.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Sets the observed age of the oldest due item for `worker` (or zero when nothing is due).
    pub fn set_worker_oldest_due_age(&self, worker: Worker, age: Duration) {
        let ms = u64::try_from(age.as_millis()).unwrap_or(u64::MAX);
        self.workers[worker as usize].oldest_due_age_ms.store(ms, Ordering::Relaxed);
    }

    /// Samples existing counters for the local console without a scrape endpoint or database query.
    pub fn report_diagnostics(&self, db: &PgPool) {
        let total = db.size() as usize;
        let idle = db.num_idle();
        let mut failures = 0_u64;
        let mut oldest = 0;
        let mut delayed = "";
        let mut most_failures = 0;
        let mut failing = "";
        for worker in Worker::ALL {
            let metrics = &self.workers[worker as usize];
            let age = metrics.oldest_due_age_ms.load(Ordering::Relaxed);
            let failed = metrics.failures.load(Ordering::Relaxed);
            failures = failures.saturating_add(failed);
            if age > oldest {
                oldest = age;
                delayed = worker.as_str();
            }
            if failed > most_failures {
                most_failures = failed;
                failing = worker.as_str();
            }
        }
        tracing::debug!(
            target: "rivet_probe",
            busy = total.saturating_sub(idle), idle, capacity = db.options().get_max_connections(),
            failures, failing, oldest, delayed,
            published = self.gateway_events_published.load(Ordering::Relaxed),
            delivered = self.gateway_events_delivered.load(Ordering::Relaxed),
            dropped = self.gateway_slow_clients_dropped.load(Ordering::Relaxed),
            wait_us = self.db_pool_acquire.sum_micros.load(Ordering::Relaxed),
            acquisitions = self.db_pool_acquire.total_count(),
            "server health"
        );
    }

    /// Formats all server metrics and live database pool counts in Prometheus text format v0.0.4.
    #[must_use]
    pub fn render(&self, db: &PgPool) -> String {
        let total_conns = usize::try_from(db.size()).unwrap_or(0);
        let idle_conns = db.num_idle();
        let in_use_conns = total_conns.saturating_sub(idle_conns);
        let max_conns = db.options().get_max_connections();
        self.render_with_pool_stats(in_use_conns, idle_conns, max_conns)
    }

    /// Renders all metrics using explicit pool counts so unit tests can exercise formatting without
    /// opening a Postgres pool.
    fn render_with_pool_stats(&self, in_use_conns: usize, idle_conns: usize, max_conns: u32) -> String {
        // Snapshot and sort API series by `(method, outcome)` so output order is deterministic.
        let mut api_series: Vec<((&'static str, Outcome), Arc<Histogram<{ API_DURATION_BUCKETS.len() }>>)> = {
            let map = self.api_calls.lock().unwrap_or_else(PoisonError::into_inner);
            map.iter().map(|(&key, hist)| (key, Arc::clone(hist))).collect()
        };
        api_series.sort_by_key(|(key, _)| *key);

        let mut out = String::with_capacity(4096);

        let _ = writeln!(out, "# HELP rivet_api_requests_total Total API requests handled by registered method name and outcome.");
        let _ = writeln!(out, "# TYPE rivet_api_requests_total counter");
        for ((method, outcome), hist) in &api_series {
            let count = hist.total_count();
            let _ = writeln!(out, "rivet_api_requests_total{{method=\"{method}\",outcome=\"{}\"}} {count}", outcome.as_str());
        }

        let _ = writeln!(out, "# HELP rivet_api_request_duration_seconds API request handling duration in seconds.");
        let _ = writeln!(out, "# TYPE rivet_api_request_duration_seconds histogram");
        for ((method, outcome), hist) in &api_series {
            let labels = format!("method=\"{method}\",outcome=\"{}\"", outcome.as_str());
            hist.render(&mut out, "rivet_api_request_duration_seconds", &API_DURATION_BUCKETS, &labels);
        }

        let open_gateways = self.gateway_connections_open.load(Ordering::Relaxed).max(0);
        let _ = writeln!(out, "# HELP rivet_gateway_connections_open Currently open WebSocket gateway connections.");
        let _ = writeln!(out, "# TYPE rivet_gateway_connections_open gauge");
        let _ = writeln!(out, "rivet_gateway_connections_open {open_gateways}");

        let published = self.gateway_events_published.load(Ordering::Relaxed);
        let _ = writeln!(out, "# HELP rivet_gateway_events_published_total Durable workspace events committed to Postgres.");
        let _ = writeln!(out, "# TYPE rivet_gateway_events_published_total counter");
        let _ = writeln!(out, "rivet_gateway_events_published_total {published}");

        let delivered = self.gateway_events_delivered.load(Ordering::Relaxed);
        let _ = writeln!(out, "# HELP rivet_gateway_events_delivered_total Durable event frames delivered to gateway clients.");
        let _ = writeln!(out, "# TYPE rivet_gateway_events_delivered_total counter");
        let _ = writeln!(out, "rivet_gateway_events_delivered_total {delivered}");

        let slow_dropped = self.gateway_slow_clients_dropped.load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "# HELP rivet_gateway_slow_clients_dropped_total Gateway clients closed after write timeouts or excessive feed lag."
        );
        let _ = writeln!(out, "# TYPE rivet_gateway_slow_clients_dropped_total counter");
        let _ = writeln!(out, "rivet_gateway_slow_clients_dropped_total {slow_dropped}");

        let _ = writeln!(out, "# HELP rivet_db_pool_connections Postgres pool connections by state.");
        let _ = writeln!(out, "# TYPE rivet_db_pool_connections gauge");
        let _ = writeln!(out, "rivet_db_pool_connections{{state=\"in_use\"}} {in_use_conns}");
        let _ = writeln!(out, "rivet_db_pool_connections{{state=\"idle\"}} {idle_conns}");

        let _ = writeln!(out, "# HELP rivet_db_pool_max_connections Configured maximum connections in the Postgres pool.");
        let _ = writeln!(out, "# TYPE rivet_db_pool_max_connections gauge");
        let _ = writeln!(out, "rivet_db_pool_max_connections {max_conns}");

        let _ = writeln!(out, "# HELP rivet_db_pool_acquire_duration_seconds Time spent waiting to acquire a Postgres connection.");
        let _ = writeln!(out, "# TYPE rivet_db_pool_acquire_duration_seconds histogram");
        self.db_pool_acquire.render(&mut out, "rivet_db_pool_acquire_duration_seconds", &DB_ACQUIRE_BUCKETS, "");

        let _ = writeln!(out, "# HELP rivet_worker_runs_total Total background worker runs.");
        let _ = writeln!(out, "# TYPE rivet_worker_runs_total counter");
        for worker in Worker::ALL {
            let runs = self.workers[worker as usize].runs.load(Ordering::Relaxed);
            let _ = writeln!(out, "rivet_worker_runs_total{{worker=\"{}\"}} {runs}", worker.as_str());
        }

        let _ = writeln!(out, "# HELP rivet_worker_failures_total Total failed background worker runs.");
        let _ = writeln!(out, "# TYPE rivet_worker_failures_total counter");
        for worker in Worker::ALL {
            let failures = self.workers[worker as usize].failures.load(Ordering::Relaxed);
            let _ = writeln!(out, "rivet_worker_failures_total{{worker=\"{}\"}} {failures}", worker.as_str());
        }

        let _ = writeln!(out, "# HELP rivet_worker_oldest_due_age_seconds Age in seconds of the oldest due item per background worker.");
        let _ = writeln!(out, "# TYPE rivet_worker_oldest_due_age_seconds gauge");
        for worker in Worker::ALL {
            if worker.tracks_due_age() {
                let age_secs = (self.workers[worker as usize].oldest_due_age_ms.load(Ordering::Relaxed) as f64) / 1_000.0;
                let _ = writeln!(out, "rivet_worker_oldest_due_age_seconds{{worker=\"{}\"}} {age_secs:.3}", worker.as_str());
            }
        }

        out
    }
}

/// Decrements `rivet_gateway_connections_open` automatically when a gateway connection task exits.
#[derive(Debug)]
pub struct GatewayMetricGuard {
    /// Shared metrics handle whose open-connection gauge is decremented on drop.
    metrics: Arc<Metrics>,
}

impl Drop for GatewayMetricGuard {
    fn drop(&mut self) {
        self.metrics.gateway_connections_open.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Builds the dedicated metrics HTTP router serving only `GET /metrics`.
///
/// Bind this router on `RIVET_METRICS_LISTEN` and never merge it into [`App::router`].
pub fn router(app: App) -> Router {
    Router::new().route("/metrics", get(scrape)).with_state(app)
}

/// Serves the current metrics snapshot in Prometheus text exposition format.
async fn scrape(State(app): State<App>) -> Response {
    let body = app.metrics.render(&app.db);
    ([(CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)], body).into_response()
}

#[cfg(test)]
mod tests {
    //! Unit tests for Prometheus text formatting, cumulative histogram buckets, and RAII gauges.

    use super::*;

    /// Verifies API counters, cumulative histogram buckets, gateway gauges, pool stats, and worker
    /// metrics render in valid Prometheus text format.
    #[test]
    fn renders_prometheus_text_format_with_cumulative_buckets() {
        let metrics = Arc::new(Metrics::new());
        metrics.record_api_call("messages.post", Outcome::Ok, Duration::from_millis(8));
        metrics.record_api_call("messages.post", Outcome::Ok, Duration::from_millis(40));
        metrics.record_api_call("channels.create", Outcome::Forbidden, Duration::from_millis(2));
        let _gw = metrics.track_gateway();
        metrics.record_events_published(5);
        metrics.record_events_delivered(12);
        metrics.record_gateway_slow_client_dropped();
        metrics.observe_db_pool_acquire(Duration::from_millis(3));
        metrics.record_worker_run(Worker::LinkPreviews, true);
        metrics.record_worker_run(Worker::LinkPreviews, false);
        metrics.set_worker_oldest_due_age(Worker::LinkPreviews, Duration::from_millis(1250));

        let text = metrics.render_with_pool_stats(3, 7, 20);
        assert!(text.contains("rivet_api_requests_total{method=\"messages.post\",outcome=\"ok\"} 2\n"));
        assert!(text.contains("rivet_api_requests_total{method=\"channels.create\",outcome=\"forbidden\"} 1\n"));
        // 8ms <= 0.01s (count 1), 40ms <= 0.05s (cumulative count 2).
        assert!(text.contains("rivet_api_request_duration_seconds_bucket{method=\"messages.post\",outcome=\"ok\",le=\"0.005\"} 0\n"));
        assert!(text.contains("rivet_api_request_duration_seconds_bucket{method=\"messages.post\",outcome=\"ok\",le=\"0.01\"} 1\n"));
        assert!(text.contains("rivet_api_request_duration_seconds_bucket{method=\"messages.post\",outcome=\"ok\",le=\"0.05\"} 2\n"));
        assert!(text.contains("rivet_api_request_duration_seconds_bucket{method=\"messages.post\",outcome=\"ok\",le=\"+Inf\"} 2\n"));
        assert!(text.contains("rivet_api_request_duration_seconds_count{method=\"messages.post\",outcome=\"ok\"} 2\n"));
        assert!(text.contains("rivet_gateway_connections_open 1\n"));
        assert!(text.contains("rivet_gateway_events_published_total 5\n"));
        assert!(text.contains("rivet_gateway_events_delivered_total 12\n"));
        assert!(text.contains("rivet_gateway_slow_clients_dropped_total 1\n"));
        assert!(text.contains("rivet_db_pool_connections{state=\"in_use\"} 3\n"));
        assert!(text.contains("rivet_db_pool_connections{state=\"idle\"} 7\n"));
        assert!(text.contains("rivet_db_pool_max_connections 20\n"));
        assert!(text.contains("rivet_db_pool_acquire_duration_seconds_count 1\n"));
        assert!(text.contains("rivet_worker_runs_total{worker=\"link_previews\"} 2\n"));
        assert!(text.contains("rivet_worker_failures_total{worker=\"link_previews\"} 1\n"));
        assert!(text.contains("rivet_worker_oldest_due_age_seconds{worker=\"link_previews\"} 1.250\n"));

        drop(_gw);
        let after = metrics.render_with_pool_stats(0, 10, 20);
        assert!(after.contains("rivet_gateway_connections_open 0\n"));
    }
}
