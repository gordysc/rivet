//! What every request shares, and how the server starts.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use anyhow::Context as _;
use axum::Router;
use axum::http::{Request, Uri};
use axum::routing::get;
use jiff::{SignedDuration, Timestamp};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::{Semaphore, watch};
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::trace::TraceLayer;

use crate::bus::Bus;
use crate::config::Config;
use crate::gateway::{self, Hub};
use crate::limits::{LimitRules, Limiter};
use crate::links::{LinkPreviewOptions, LinkRuntime};
use crate::mail::Mailer;
use crate::presence::{Presence, PresenceTimings};
use crate::rpc::Rpc;
use crate::storage::Storage;
use crate::totp::SecretKey;
use crate::{
    accounts, activity, admin, apps, bookmarks, channels, drafts, emoji, files, groups, invites, links, members, messages, notify, pins,
    presence, reminders, saved, scheduled, search, sections, threads, workspaces,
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
}

impl Default for AppOptions {
    fn default() -> Self {
        Self {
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
}

impl App {
    /// Connects to everything, brings the database up to date, and starts background tasks.
    ///
    /// # Errors
    ///
    /// When Postgres, Redis or file storage can't be reached, a migration fails, or configuration is invalid.
    pub async fn start(config: &Config) -> anyhow::Result<Self> {
        let secret_key = config.secret_key.as_ref().map(SecretKey::from_secret).transpose()?;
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
        let options = AppOptions {
            limits: LimitRules::from_config(config),
            mailer,
            secret_key,
            trusted_proxies: config.trusted_proxies,
            storage: Storage::from_config(config)?,
            max_file_bytes: config.max_file_mb.saturating_mul(1024 * 1024),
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
        let hub = Arc::new(Hub::new(db.clone()));
        hub.attach(bus.clone());
        let presence = Arc::new(Presence::start(db.clone(), bus.clone(), options.presence));
        let limits = Limiter::with_prefix(bus.redis_connection(), options.limit_prefix, options.clock.clone(), options.limits);
        tokio::spawn(gateway::listen(bus.clone(), Arc::clone(&hub)));
        tokio::spawn(files::run_sweep(db.clone(), options.storage.clone()));
        let app = Self {
            db,
            bus,
            hub,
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
        };
        // Clone the cheap shared handles into the spawned tasks so each future is `Send + 'static`.
        tokio::spawn(members::expire_statuses(app.clone()));
        tokio::spawn(links::run_worker(app.clone()));
        tokio::spawn(reminders::run_due_work(app.clone()));
        app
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
        let mut tx = self.db.begin().await?;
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
        let rpc = emoji::routes(rpc);
        let rpc = threads::routes(rpc);
        let rpc = activity::routes(rpc);
        search::routes(rpc)
    }

    /// Everything the server answers.
    pub fn router(self) -> Router {
        let rpc = Self::rpc_routes();
        Router::new()
            .route("/health", get(health))
            .route("/gateway", get(gateway::connect))
            // Keep gzip off `/files`, `/links/images`, and `/emoji` so streamed downloads and byte ranges keep exact lengths.
            .merge(rpc.into_router().layer(CompressionLayer::new()))
            .merge(apps::http_routes())
            .merge(files::http_routes())
            .merge(links::http_routes())
            .merge(emoji::http_routes())
            .layer(CatchPanicLayer::new())
            .layer(TraceLayer::new_for_http().make_span_with(make_http_span))
            .with_state(self)
    }
}

/// Builds the tracing span for an incoming HTTP request, redacting webhook secrets from `/hooks/`
/// URIs so secrets never reach application or access logs.
fn make_http_span<B>(request: &Request<B>) -> tracing::Span {
    let uri = redact_uri(request.uri());
    tracing::info_span!(
        "request",
        method = %request.method(),
        uri = %uri,
        version = ?request.version(),
    )
}

/// Strips the secret path segment and any query string from `/hooks/...` request URIs before
/// logging. All other paths are returned without allocation.
pub(crate) fn redact_uri(uri: &Uri) -> Cow<'_, str> {
    let path = uri.path();
    if let Some(rest) = path.strip_prefix("/hooks/") {
        let id = rest.split('/').next().unwrap_or("");
        if id.is_empty() {
            return Cow::Borrowed("/hooks/[redacted]");
        }
        return Cow::Owned(format!("/hooks/{id}/[redacted]"));
    }
    Cow::Borrowed(path)
}

/// Says whether this server can do its job, for a load balancer to ask.
async fn health(axum::extract::State(app): axum::extract::State<App>) -> crate::Result<&'static str> {
    sqlx::query("select 1").execute(&app.db).await?;
    Ok("ok")
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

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

    /// Verifies `/hooks/{id}/{secret}` never logs its secret segment or query parameters.
    #[test]
    fn redact_uri_and_http_span_hide_webhook_secrets() {
        let secret = "rvw_super_secret_value";
        let uri: Uri = format!("/hooks/019ae000-0000-7000-8000-000000000001/{secret}?token=leak").parse().unwrap();
        let redacted = redact_uri(&uri);
        assert_eq!(redacted, "/hooks/019ae000-0000-7000-8000-000000000001/[redacted]");
        assert!(!redacted.contains(secret));
        assert!(!redacted.contains("leak"));

        let request = Request::builder().method("POST").uri(uri).body(()).unwrap();
        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(buffer.clone()).finish();
        tracing::subscriber::with_default(subscriber, || {
            let span = make_http_span(&request);
            let _entered = span.enter();
            tracing::info!("handled webhook request");
        });
        let logged = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("/hooks/019ae000-0000-7000-8000-000000000001/[redacted]"), "missing redacted path: {logged}");
        assert!(!logged.contains(secret), "request span leaked webhook secret: {logged}");
        assert!(!logged.contains("leak"), "request span leaked query string: {logged}");

        let api: Uri = "/api/messages.post".parse().unwrap();
        assert_eq!(redact_uri(&api), "/api/messages.post");

        let bare: Uri = "/hooks/".parse().unwrap();
        assert_eq!(redact_uri(&bare), "/hooks/[redacted]");
    }
}
