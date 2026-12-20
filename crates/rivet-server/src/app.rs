//! What every request shares, and how the server starts.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use axum::Router;
use axum::middleware;
use axum::routing::get;
use jiff::{SignedDuration, Timestamp};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::{Semaphore, watch};
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;

use crate::apps::{AppEventsOptions, AppEventsRuntime};
use crate::bus::Bus;
use crate::canvases::live::CanvasHub;
use crate::compliance::ComplianceOptions;
use crate::config::Config;
use crate::exports::{ExportOptions, ExportRuntime};
use crate::gateway::{self, Hub};
use crate::imports::{ImportOptions, ImportRuntime};
use crate::limits::{LimitRules, Limiter};
use crate::links::{LinkPreviewOptions, LinkRuntime};
use crate::lists::ListLimits;
use crate::mail::Mailer;
use crate::metrics::Metrics;
use crate::ops::{Drain, DrainConfig};
use crate::presence::{Presence, PresenceTimings};
use crate::rpc::Rpc;
use crate::sso::{SsoOptions, SsoRuntime};
use crate::storage::Storage;
use crate::totp::SecretKey;
use crate::{
    accounts, activity, admin, apps, bookmarks, canvases, channels, compliance, drafts, emoji, exports, files, groups, imports, invites,
    links, lists, members, messages, metrics, notify, ops, pins, presence, reminders, saved, scheduled, scim, search, sections, sso,
    threads, workspaces,
};

/// Maximum single sleep slice inside [`Clock::sleep_until`], avoiding Tokio timer-wheel caps on
/// far-future deadlines while keeping idle wakeups negligible.
const MAX_CLOCK_SLEEP: Duration = Duration::from_secs(24 * 60 * 60);

/// The server's clock. Production uses wall time; tests can advance it without sleeping.
#[derive(Clone, Debug)]
pub struct Clock {
    /// Milliseconds added to wall time; zero in production and shared across clones via `Arc`.
    offset_ms: Arc<AtomicI64>,
    /// Broadcasts each [`advance`](Self::advance) call so [`sleep_until`](Self::sleep_until)
    /// timers recompute their remaining wait immediately.
    ticks: watch::Sender<u64>,
}

impl Default for Clock {
    fn default() -> Self {
        Self { offset_ms: Arc::new(AtomicI64::new(0)), ticks: watch::channel(0).0 }
    }
}

impl Clock {
    /// The current time.
    #[must_use]
    pub fn now(&self) -> Timestamp {
        let offset = self.offset_ms.load(Ordering::Relaxed);
        Timestamp::now().checked_add(SignedDuration::from_millis(offset)).unwrap_or_else(|_| Timestamp::now())
    }

    /// Moves this clock forward by `duration` and wakes any sleepers waiting on
    /// [`sleep_until`](Self::sleep_until).
    pub fn advance(&self, duration: Duration) {
        let ms = i64::try_from(duration.as_millis()).unwrap_or(i64::MAX);
        self.offset_ms.fetch_add(ms, Ordering::Relaxed);
        self.ticks.send_modify(|tick| *tick = tick.wrapping_add(1));
    }

    /// Waits until [`now`](Self::now) reaches or passes `deadline`, waking immediately when
    /// [`advance`](Self::advance) moves the clock forward.
    pub async fn sleep_until(&self, deadline: Timestamp) {
        let mut ticks = self.ticks.subscribe();
        loop {
            // Mark the current tick as seen before reading `now()` so an `advance` racing with the
            // read still leaves `ticks.changed()` ready immediately.
            ticks.borrow_and_update();
            let now = self.now();
            if now >= deadline {
                return;
            }
            let remaining = deadline.duration_since(now);
            let wait = Duration::try_from(remaining).unwrap_or(Duration::ZERO).min(MAX_CLOCK_SLEEP);
            if wait.is_zero() {
                return;
            }
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                changed = ticks.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

/// Lifetimes and attempt limits for sign-in flows. Tests can shorten or tighten them.
#[derive(Clone, Copy, Debug)]
pub struct AuthTiming {
    /// How long an email verification or password reset code stays valid.
    pub code_ttl: Duration,
    /// How many wrong guesses a single email or reset code allows before it is closed.
    pub code_max_attempts: i32,
    /// How long a two-factor sign-in challenge stays valid.
    pub challenge_ttl: Duration,
    /// How many wrong guesses a two-factor challenge allows.
    pub challenge_max_attempts: i32,
    /// How long an unconfirmed two-factor setup stays valid.
    pub totp_setup_ttl: Duration,
    /// How long a signed-in session stays valid.
    pub session_ttl: Duration,
    /// Minimum time between `last_used_at` updates for a session.
    pub session_touch_interval: Duration,
    /// Minimum time between `last_used_at` updates for a bot token or webhook.
    pub bot_token_touch_interval: Duration,
}

impl Default for AuthTiming {
    fn default() -> Self {
        Self {
            code_ttl: Duration::from_secs(15 * 60),
            code_max_attempts: 5,
            challenge_ttl: Duration::from_secs(5 * 60),
            challenge_max_attempts: 5,
            totp_setup_ttl: Duration::from_secs(15 * 60),
            session_ttl: Duration::from_secs(90 * 24 * 60 * 60),
            session_touch_interval: Duration::from_secs(60),
            bot_token_touch_interval: Duration::from_secs(5 * 60),
        }
    }
}

/// Optional settings for [`App::with_options`].
#[derive(Clone, Debug)]
pub struct AppOptions {
    /// Deleted characters to keep before rebuilding the canvas snapshot.
    pub canvas_max_dead_chars: usize,
    /// Deleted blocks to keep before rebuilding the canvas snapshot.
    pub canvas_max_dead_blocks: usize,
    /// Rate-limit windows and caps.
    pub limits: LimitRules,
    /// Prefix for Redis rate-limit keys.
    pub limit_prefix: String,
    /// Outgoing mail transport.
    pub mailer: Mailer,
    /// Key for encrypting two-factor secrets at rest.
    pub secret_key: Option<SecretKey>,
    /// How many reverse proxies sit in front of this server.
    pub trusted_proxies: usize,
    /// Server clock.
    pub clock: Clock,
    /// Sign-in lifetimes and attempt limits.
    pub timing: AuthTiming,
    /// Heartbeat, sweep, grace, and rate-limit intervals for presence.
    pub presence: PresenceTimings,
    /// Where uploaded files and thumbnails live. In memory by default, so they go when the server stops.
    pub storage: Storage,
    /// Largest file upload accepted, in bytes.
    pub max_file_bytes: u64,
    /// Maximum time a search transaction may spend on a single SQL statement.
    pub search_timeout: Duration,
    /// Timeouts, size limits, cache lifetimes, and test-only targets for link preview fetches.
    pub links: LinkPreviewOptions,
    /// Readiness timeout and graceful drain timings.
    pub drain: DrainConfig,
    /// OpenID Connect settings, operator-verified domains, and outbound fetch policy.
    pub sso: SsoOptions,
    /// Per-workspace and per-list limits enforced by [`crate::lists`].
    pub list_limits: ListLimits,
    /// Timing and TTL settings for message retention, released-hold cleanup, and event log trimming.
    pub compliance: ComplianceOptions,
    /// Timeouts, retry policy, concurrency limits, and test-only targets for outgoing app events.
    pub app_events: AppEventsOptions,
    /// Size, duration, retention, concurrency, and lease settings for workspace data exports.
    pub exports: ExportOptions,
    /// Archive safety, concurrency, file-download, and lease settings for workspace Slack imports.
    pub imports: ImportOptions,
}

impl Default for AppOptions {
    fn default() -> Self {
        Self {
            canvas_max_dead_chars: rivet_core::canvas_crdt::MAX_DEAD_CHARS,
            canvas_max_dead_blocks: rivet_core::canvas_crdt::MAX_DEAD_BLOCKS,
            limits: LimitRules::default(),
            limit_prefix: "rivet:limit".into(),
            mailer: Mailer::discard(),
            secret_key: None,
            trusted_proxies: 0,
            clock: Clock::default(),
            timing: AuthTiming::default(),
            presence: PresenceTimings::default(),
            storage: Storage::memory(),
            max_file_bytes: 1024 * 1024 * 1024,
            search_timeout: Duration::from_secs(3),
            links: LinkPreviewOptions::default(),
            drain: DrainConfig::default(),
            sso: SsoOptions::default(),
            list_limits: ListLimits::default(),
            compliance: ComplianceOptions::default(),
            app_events: AppEventsOptions::default(),
            exports: ExportOptions::default(),
            imports: ImportOptions::default(),
        }
    }
}

/// The server's connections. Clones are cheap and share them.
#[derive(Clone, Debug)]
pub struct App {
    /// The database.
    pub db: PgPool,
    /// Reaches the other servers.
    pub bus: Bus,
    /// The clients connected to this one.
    pub hub: Arc<Hub>,
    /// Live collaborative canvas feeds and ephemeral viewer presence on this server.
    pub canvases: Arc<CanvasHub>,
    /// Cleanup thresholds for deleted characters and blocks, respectively.
    pub(crate) canvas_cleanup: (usize, usize),
    /// Tracks who is here and announces presence changes.
    pub presence: Arc<Presence>,
    /// Rate limits, shared through Redis when configured.
    pub limits: Limiter,
    /// Outgoing mail, over SMTP or into a folder.
    pub mailer: Mailer,
    /// Key for encrypting two-factor secrets at rest, when configured.
    pub secret_key: Option<SecretKey>,
    /// How many reverse proxies sit in front of this server.
    pub trusted_proxies: usize,
    /// The server's clock.
    pub clock: Clock,
    /// Lifetimes and attempt limits for sign-in flows.
    pub timing: AuthTiming,
    /// Where uploaded files and thumbnails live.
    pub storage: Storage,
    /// Largest file upload accepted, in bytes.
    pub max_file_bytes: u64,
    /// Limits how many image thumbnails decode at once.
    pub thumbnail_slots: Arc<Semaphore>,
    /// How long an upload waits for its thumbnail before answering without it.
    pub thumbnail_wait: Duration,
    /// Maximum time a search transaction may spend on a single SQL statement.
    pub search_timeout: Duration,
    /// Background link preview runtime, TLS config, concurrency limits, and worker wake handle.
    pub links: Arc<LinkRuntime>,
    /// Bounded Prometheus metrics registry shared by handlers, gateways, and background workers.
    pub metrics: Arc<Metrics>,
    /// Readiness and graceful-shutdown coordinator shared across listeners, gateways, and workers.
    pub drain: Arc<Drain>,
    /// OpenID Connect runtime, discovery and JWKS caches, and operator-verified domain map.
    pub sso: Arc<SsoRuntime>,
    /// Per-workspace and per-list limits enforced by [`crate::lists`].
    pub list_limits: ListLimits,
    /// Timing and TTL settings for message retention, legal hold cleanup, and event log trimming.
    pub compliance: ComplianceOptions,
    /// Background outgoing app event runtime, TLS config, concurrency limits, and worker wake handle.
    pub app_events: Arc<AppEventsRuntime>,
    /// Background export runtime, concurrency permits, limits, and worker wake handle.
    pub exports: Arc<ExportRuntime>,
    /// Background Slack import runtime, concurrency permits, limits, TLS config, and worker wake handle.
    pub imports: Arc<ImportRuntime>,
}

impl App {
    /// Connects to everything, brings the database up to date, and starts background tasks.
    ///
    /// # Errors
    ///
    /// When Postgres, Redis or file storage can't be reached, a migration fails, or configuration is invalid.
    pub async fn start(config: &Config) -> anyhow::Result<Self> {
        anyhow::ensure!(config.event_log_days >= 1, "RIVET_EVENT_LOG_DAYS must be at least 1.");
        anyhow::ensure!(config.export_retention_days >= 1, "RIVET_EXPORT_RETENTION_DAYS must be at least 1.");
        anyhow::ensure!(config.export_max_mb >= 1, "RIVET_EXPORT_MAX_MB must be at least 1.");
        anyhow::ensure!(config.export_max_duration_secs >= 10, "RIVET_EXPORT_MAX_DURATION_SECS must be at least 10.");
        anyhow::ensure!(config.export_max_concurrent_server >= 1, "RIVET_EXPORT_MAX_CONCURRENT_SERVER must be at least 1.");
        anyhow::ensure!(config.export_max_concurrent_workspace >= 1, "RIVET_EXPORT_MAX_CONCURRENT_WORKSPACE must be at least 1.");
        anyhow::ensure!(config.import_max_archive_mb >= 1, "RIVET_IMPORT_MAX_ARCHIVE_MB must be at least 1.");
        anyhow::ensure!(config.import_max_unpacked_mb >= 1, "RIVET_IMPORT_MAX_UNPACKED_MB must be at least 1.");
        anyhow::ensure!(config.import_max_entries >= 1, "RIVET_IMPORT_MAX_ENTRIES must be at least 1.");
        anyhow::ensure!(config.import_max_compression_ratio >= 1, "RIVET_IMPORT_MAX_COMPRESSION_RATIO must be at least 1.");
        anyhow::ensure!(config.import_max_json_mb >= 1, "RIVET_IMPORT_MAX_JSON_MB must be at least 1.");
        anyhow::ensure!(config.import_max_json_depth >= 8, "RIVET_IMPORT_MAX_JSON_DEPTH must be at least 8.");
        anyhow::ensure!(config.import_max_duration_secs >= 10, "RIVET_IMPORT_MAX_DURATION_SECS must be at least 10.");
        anyhow::ensure!(config.import_max_concurrent_server >= 1, "RIVET_IMPORT_MAX_CONCURRENT_SERVER must be at least 1.");
        anyhow::ensure!(config.import_max_concurrent_workspace >= 1, "RIVET_IMPORT_MAX_CONCURRENT_WORKSPACE must be at least 1.");
        let secret_key = config.secret_key.as_ref().map(SecretKey::from_secret).transpose()?;
        let sso = SsoOptions::from_config(config)?;
        let mailer = Mailer::from_config(config)?;
        let db = PgPoolOptions::new()
            .max_connections(config.database_connections)
            .acquire_timeout(Duration::from_secs(10))
            .connect(config.database_url.expose())
            .await
            .context("couldn't connect to Postgres")?;
        sqlx::migrate!().run(&db).await.context("couldn't bring the database up to date")?;
        let bus = match &config.redis_url {
            Some(url) => Bus::redis(url.expose()).await.context("couldn't connect to Redis")?,
            None => Bus::local(),
        };
        let public_url = sso.public_url.clone();
        let options = AppOptions {
            limits: LimitRules::from_config(config),
            mailer,
            secret_key,
            trusted_proxies: config.trusted_proxies,
            storage: Storage::from_config(config)?,
            max_file_bytes: config.max_file_mb.saturating_mul(1024 * 1024),
            drain: DrainConfig::from_config(config),
            sso,
            compliance: ComplianceOptions {
                event_log_ttl: Duration::from_secs(u64::from(config.event_log_days).saturating_mul(24 * 60 * 60)),
                ..ComplianceOptions::default()
            },
            app_events: AppEventsOptions { public_url, ..AppEventsOptions::default() },
            exports: ExportOptions::from_config(config),
            imports: ImportOptions::from_config(config),
            ..AppOptions::default()
        };
        Ok(Self::with_options(db, bus, options))
    }

    /// An app over a database that's already up to date, with default options. Must be called
    /// inside a Tokio runtime.
    #[must_use]
    pub fn new(db: PgPool, bus: Bus) -> Self {
        Self::with_options(db, bus, AppOptions::default())
    }

    /// An app over a database that's already up to date, with custom options. Must be called
    /// inside a Tokio runtime.
    #[must_use]
    pub fn with_options(db: PgPool, bus: Bus, options: AppOptions) -> Self {
        let metrics = Arc::new(Metrics::new());
        let drain = Arc::new(Drain::new(options.drain));
        let hub = Arc::new(Hub::new(db.clone()));
        hub.attach(bus.clone());
        let canvases = Arc::new(CanvasHub::new(db.clone()));
        canvases.attach(bus.clone());
        let presence =
            Arc::new(Presence::start_with_ops(db.clone(), bus.clone(), options.presence, Arc::clone(&metrics), Arc::clone(&drain)));
        let limits = Limiter::with_prefix(bus.redis_connection(), options.limit_prefix, options.clock.clone(), options.limits);
        tokio::spawn(gateway::listen(bus.clone(), Arc::clone(&hub)));
        tokio::spawn(files::run_sweep(db.clone(), options.storage.clone(), Arc::clone(&metrics), Arc::clone(&drain)));
        let app = Self {
            db,
            bus,
            hub,
            canvases,
            canvas_cleanup: (options.canvas_max_dead_chars, options.canvas_max_dead_blocks),
            presence,
            limits,
            mailer: options.mailer,
            secret_key: options.secret_key,
            trusted_proxies: options.trusted_proxies,
            clock: options.clock,
            timing: options.timing,
            storage: options.storage,
            max_file_bytes: options.max_file_bytes,
            thumbnail_slots: Arc::new(Semaphore::new(files::MAX_THUMBNAIL_JOBS)),
            thumbnail_wait: files::THUMBNAIL_WAIT,
            search_timeout: options.search_timeout,
            links: Arc::new(LinkRuntime::new(options.links)),
            metrics,
            drain,
            sso: Arc::new(SsoRuntime::new(options.sso)),
            list_limits: options.list_limits,
            compliance: options.compliance,
            app_events: Arc::new(AppEventsRuntime::new(options.app_events)),
            exports: Arc::new(ExportRuntime::new(options.exports)),
            imports: Arc::new(ImportRuntime::new(options.imports)),
        };
        // Clone the cheap shared handles into the spawned tasks so each future is `Send + 'static`.
        tokio::spawn(members::expire_statuses(app.clone()));
        tokio::spawn(links::run_worker(app.clone()));
        tokio::spawn(apps::run_worker(app.clone()));
        tokio::spawn(reminders::run_due_work(app.clone()));
        tokio::spawn(sso::run_sweep(app.clone()));
        tokio::spawn(compliance::run_retention_worker(app.clone()));
        tokio::spawn(compliance::run_event_trim_worker(app.clone()));
        if options.exports.run_background_worker {
            tokio::spawn(exports::run_worker(app.clone()));
            tokio::spawn(exports::run_sweep(app.clone()));
        }
        if app.imports.options.run_background_worker {
            tokio::spawn(imports::run_worker(app.clone()));
        }
        app
    }

    /// Starts a Postgres transaction and records how long acquiring a pool connection took.
    ///
    /// # Errors
    ///
    /// When Postgres can't open a connection or start the transaction.
    pub(crate) async fn begin_db(&self) -> sqlx::Result<Transaction<'static, Postgres>> {
        let started = Instant::now();
        let tx = self.db.begin().await;
        self.metrics.observe_db_pool_acquire(started.elapsed());
        tracing::debug!(target: "rivet_probe", elapsed_us = started.elapsed().as_micros() as u64, "database begin");
        tx
    }

    /// The current time according to this server's clock.
    #[must_use]
    pub fn now(&self) -> Timestamp {
        self.clock.now()
    }

    /// Starts a read-only, repeatable-read transaction so an access check and the reads that follow
    /// see one moment of the database.
    ///
    /// # Errors
    ///
    /// When Postgres can't start the transaction.
    pub async fn snapshot(&self) -> crate::Result<Transaction<'static, Postgres>> {
        let mut tx = self.begin_db().await?;
        sqlx::query("set transaction isolation level repeatable read, read only").execute(&mut *tx).await?;
        Ok(tx)
    }

    /// Builds the RPC router with every registered API method.
    ///
    /// Exposed separately from [`router`](Self::router) so tests can inspect every method's
    /// declared bot scope without starting a database.
    #[must_use]
    pub fn rpc_routes() -> Rpc {
        let rpc = Rpc::default();
        let rpc = accounts::routes(rpc);
        let rpc = workspaces::routes(rpc);
        let rpc = admin::routes(rpc);
        let rpc = apps::routes(rpc);
        let rpc = invites::routes(rpc);
        let rpc = members::routes(rpc);
        let rpc = groups::routes(rpc);
        let rpc = channels::routes(rpc);
        let rpc = canvases::routes(rpc);
        let rpc = messages::routes(rpc);
        let rpc = notify::routes(rpc);
        let rpc = presence::routes(rpc);
        let rpc = pins::routes(rpc);
        let rpc = bookmarks::routes(rpc);
        let rpc = saved::routes(rpc);
        let rpc = sections::routes(rpc);
        let rpc = reminders::routes(rpc);
        let rpc = scheduled::routes(rpc);
        let rpc = drafts::routes(rpc);
        let rpc = files::routes(rpc);
        let rpc = links::routes(rpc);
        let rpc = lists::routes(rpc);
        let rpc = emoji::routes(rpc);
        let rpc = sso::routes(rpc);
        let rpc = scim::routes(rpc);
        let rpc = threads::routes(rpc);
        let rpc = activity::routes(rpc);
        let rpc = search::routes(rpc);
        let rpc = compliance::routes(rpc);
        let rpc = exports::routes(rpc);
        imports::routes(rpc)
    }

    /// The dedicated Prometheus metrics router, to bind on `RIVET_METRICS_LISTEN` separately from
    /// [`Self::router`].
    pub fn metrics_router(&self) -> Router {
        metrics::router(self.clone())
    }

    /// Everything the server answers.
    pub fn router(self) -> Router {
        let rpc = Self::rpc_routes();
        Router::new()
            .merge(ops::health_routes())
            .route("/gateway", get(gateway::connect))
            // Keep gzip off `/files`, `/links/images`, `/emoji`, `/holds/.../files/...`, and `/exports/.../download/...` so streamed downloads keep exact lengths.
            .merge(rpc.into_router().layer(CompressionLayer::new()))
            .merge(apps::http_routes())
            .merge(canvases::http_routes())
            .merge(files::http_routes())
            .merge(links::http_routes())
            .merge(emoji::http_routes())
            .merge(sso::http_routes())
            .merge(compliance::http_routes())
            .merge(scim::http_routes())
            .merge(exports::http_routes())
            .merge(imports::http_routes())
            .layer(CatchPanicLayer::new())
            .layer(middleware::from_fn(ops::trace_request))
            .with_state(self)
    }
}
