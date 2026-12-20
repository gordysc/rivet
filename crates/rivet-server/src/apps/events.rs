//! Outgoing signed app event subscriptions, URL verification challenges, ordered per-channel
//! delivery outbox, retries with backoff and `Retry-After`, and failure auto-pausing.
//!
//! # Delivery architecture
//!
//! Workspaces without event subscriptions pay zero extra queries on writes and zero scans in the
//! background worker. Each active subscription keeps a cursor (`cursor_seq`) in Postgres's durable
//! `events` log. Because [`Change`] serialises every workspace write behind
//! a workspace row lock, `events.seq` advances strictly in commit order and no late-committing
//! transaction can ever appear behind the cursor.
//!
//! The background worker ingests new events past `cursor_seq` into `app_event_deliveries` (locking
//! only the subscription row, never the workspace row), assigns each `(app_id, event_seq,
//! event_type)` a stable [`rivet_core::AppEventId`], and claims only the earliest pending row per
//! `(app_id, order_key)` across competing servers with `for update skip locked` and a fenced lease.
//! Before every delivery attempt, the worker re-checks the live app, scopes, bot status, channel
//! membership, and live entity rows inside a read snapshot, then sends the signed HTTPS `POST`
//! using `links::fetch::post_json` with no database transaction or lock held.
//!
//! # Lock order
//!
//! Every transaction touching outgoing app-event tables follows the global lock order documented
//! on [`crate::sso::domain_lock_key`]:
//!
//! `workspaces` (Tier 5, via [`Change`]) -> `app_event_subscriptions` -> `app_event_deliveries`
//! -> `app_event_secrets`.
//!
//! Background worker transactions that do not lock `workspaces` still acquire rows in the same
//! strictly ascending table order (`app_event_subscriptions` before `app_event_deliveries` before
//! `app_event_secrets`), while `claim_deliveries`, `delete_fenced`, and `release_lease` touch only
//! `app_event_deliveries`. That prevents deadlocks between `finish_delivery` and `apps.removeEvents`
//! (whose delete cascades from `app_event_subscriptions` to `app_event_deliveries`).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use aws_lc_rs::hmac;
use axum::body::Bytes;
use http::header::{HeaderName, HeaderValue};
use jiff::{SignedDuration, Timestamp};
use rivet_core::account::Secret;
use rivet_core::apps::{
    APP_EVENT_ID_HEADER, APP_EVENT_SCHEMA_VERSION, APP_EVENT_SIGNATURE_HEADER, APP_EVENT_TIMESTAMP_HEADER, AppEventChannel, AppEventMember,
    AppEventMessage, AppEventPayload, AppEventRequest, AppEventType, BotScopes, ChallengeResponse, DEFAULT_DELIVERY_HISTORY_LIMIT,
    EventDeliveryRecord, EventSubscription, GetEvents, GetEventsOutput, MAX_DELIVERY_HISTORY_LIMIT, RemoveEvents, RotateEventsSecret,
    RotatedEventsSecret, SetEvents, SetEventsOutput, SetEventsPaused, TestEvents, TestEventsOutput, normalize_event_types,
};
use rivet_core::blocks::Block;
use rivet_core::channel::ChannelKind;
use rivet_core::workspace::Role;
use rivet_core::{ApiError, AppEventId, BotAppId, ChannelId, Empty, Event, EventSeq, MemberId, MessageId, WorkspaceId};
use serde_json::json;
use sqlx::types::Json;
use sqlx::{PgConnection, PgPool};
use subtle::ConstantTimeEq as _;
use tokio::sync::futures::Notified;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, broadcast};
use tokio_rustls::TlsConnector;
use tracing::Instrument as _;
use uuid::Uuid;

use crate::admin::record_audit;
use crate::apps::{AppRow, fetch_app, require_can_manage_app, require_manage_apps};
use crate::auth::{Actor, new_token};
use crate::bus::Notice;
use crate::change::Change;
use crate::links::build_tls_connector;
use crate::links::fetch::{FetchFailure, PostConfig, post_json, validate_https_url};
use crate::metrics::Worker;
use crate::reminders::due_age;
use crate::rpc::Rpc;
use crate::{App, Result, mail};

/// Maximum active subscriptions ingested per worker cycle.
const INGEST_SUBS_BATCH: i64 = 32;

/// Maximum log events scanned per subscription inside one short ingest transaction.
const INGEST_EVENTS_BATCH: i64 = 200;

/// Maximum due deliveries claimed in one worker cycle.
const CLAIM_BATCH: usize = 32;

/// Maximum history records retained per app in `app_event_delivery_history`.
const MAX_HISTORY_PER_APP: i64 = 100;

/// How often the worker clears expired `previous_secret` columns from `app_event_secrets`.
const SECRET_SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// AAD slot label binding the current signing secret ciphertext to its column.
const AAD_CURRENT: &[u8] = b"current";

/// AAD slot label binding the previous signing secret ciphertext during a rotation grace window.
const AAD_PREVIOUS: &[u8] = b"previous";

/// Tuning, retry, concurrency, and test options for outgoing app events, configured via `AppOptions`.
///
/// [`Self::allowed_loopback_targets`] is empty in production and never read from environment
/// variables; tests can populate it with specific local receiver `(ip, port)` addresses.
#[derive(Clone, Debug)]
pub struct AppEventsOptions {
    /// Time limit for one DNS lookup, TCP connect, or TLS handshake.
    pub connect_timeout: Duration,
    /// Total time limit for one signed HTTP callback attempt.
    pub total_timeout: Duration,
    /// Maximum total bytes of HTTP response headers accepted per hop.
    pub max_header_bytes: usize,
    /// Maximum response body bytes read per attempt.
    pub max_response_bytes: usize,
    /// Maximum delivery attempts per event before dropping it.
    pub max_attempts: u32,
    /// Maximum age of an event from `events.created_at` before it expires and stops retrying.
    pub max_delivery_age: Duration,
    /// Base wait before the first retry; doubles on each failure with random jitter.
    pub retry_base_delay: Duration,
    /// Upper bound on computed exponential retry backoff.
    pub retry_max_delay: Duration,
    /// Upper bound honoured from a receiver's `Retry-After` header.
    pub max_retry_after: Duration,
    /// Number of consecutive failed delivery attempts before pausing the subscription automatically.
    pub pause_after_failures: u32,
    /// Overlap duration during which both the old and new secrets co-sign outgoing requests.
    pub secret_rotation_grace: Duration,
    /// Lease duration held by a server while delivering one event before another server can take over.
    pub lease_ttl: Duration,
    /// How often the background worker polls Postgres when idle.
    pub poll_interval: Duration,
    /// Maximum simultaneous outbound event callbacks across the whole server.
    pub max_concurrent_deliveries: usize,
    /// Maximum simultaneous outbound event callbacks for any single workspace.
    pub max_workspace_deliveries: usize,
    /// Maximum simultaneous outbound event callbacks for any single app.
    pub max_app_deliveries: usize,
    /// Total time limit for synchronous slash command, interaction, and modal submission callbacks.
    pub command_timeout: Duration,
    /// How long a slash command or interaction `response_url` remains valid.
    pub response_url_ttl: Duration,
    /// Maximum number of delayed posts accepted by a single `response_url`.
    pub response_url_max_uses: u32,
    /// How long a single-use `trigger_id` remains valid for `views.open`.
    pub trigger_ttl: Duration,
    /// How long an open modal remains active before expiring.
    pub modal_ttl: Duration,
    /// How long a safely fetched external image attached to an ephemeral message or modal stays available.
    pub ephemeral_image_ttl: Duration,
    /// Optional public base URL of this server (no trailing slash) used when formatting `response_url`.
    pub public_url: Option<String>,
    /// Explicit loopback `(ip, port)` targets permitted for tests only. Always empty in production.
    pub allowed_loopback_targets: Vec<SocketAddr>,
}

impl Default for AppEventsOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(3),
            total_timeout: Duration::from_secs(5),
            max_header_bytes: 16 * 1024,
            max_response_bytes: 16 * 1024,
            max_attempts: 8,
            max_delivery_age: Duration::from_secs(24 * 60 * 60),
            retry_base_delay: Duration::from_secs(5),
            retry_max_delay: Duration::from_secs(30 * 60),
            max_retry_after: Duration::from_secs(60 * 60),
            pause_after_failures: 10,
            secret_rotation_grace: Duration::from_secs(24 * 60 * 60),
            lease_ttl: Duration::from_secs(30),
            poll_interval: Duration::from_secs(2),
            max_concurrent_deliveries: 32,
            max_workspace_deliveries: 8,
            max_app_deliveries: 4,
            command_timeout: Duration::from_secs(3),
            response_url_ttl: Duration::from_secs(30 * 60),
            response_url_max_uses: 5,
            trigger_ttl: Duration::from_secs(30),
            modal_ttl: Duration::from_secs(30 * 60),
            ephemeral_image_ttl: Duration::from_secs(60 * 60),
            public_url: None,
            allowed_loopback_targets: Vec::new(),
        }
    }
}

/// Caps simultaneous outbound app event deliveries globally, per workspace, and per app so one
/// slow receiver can never slow other apps or workspaces.
#[derive(Debug)]
struct DeliveryLimiter {
    /// Server-wide concurrency cap.
    global: Arc<Semaphore>,
    /// Per-workspace concurrency cap.
    per_workspace: usize,
    /// Per-app concurrency cap.
    per_app: usize,
    /// Live per-workspace semaphores held weakly so idle workspaces take no memory.
    workspaces: Mutex<HashMap<WorkspaceId, Weak<Semaphore>>>,
    /// Live per-app semaphores held weakly so idle apps take no memory.
    apps: Mutex<HashMap<BotAppId, Weak<Semaphore>>>,
}

/// Held concurrency permits for one outbound event delivery; released automatically on drop.
#[derive(Debug)]
pub(super) struct DeliveryPermit {
    /// Global permit (dropped first).
    _global: OwnedSemaphorePermit,
    /// Workspace permit (dropped second).
    _workspace: OwnedSemaphorePermit,
    /// App permit (dropped third).
    _app: OwnedSemaphorePermit,
}

impl DeliveryLimiter {
    /// Creates a new limiter with global, per-workspace, and per-app caps.
    fn new(global: usize, per_workspace: usize, per_app: usize) -> Self {
        Self {
            global: Arc::new(Semaphore::new(global.max(1))),
            per_workspace: per_workspace.max(1),
            per_app: per_app.max(1),
            workspaces: Mutex::new(HashMap::new()),
            apps: Mutex::new(HashMap::new()),
        }
    }

    /// Acquires app, workspace, and global slots without waiting, or returns `None` when any cap
    /// is full.
    fn try_acquire(&self, workspace: WorkspaceId, app: BotAppId) -> Option<DeliveryPermit> {
        let app_sem = keyed_semaphore(&self.apps, app, self.per_app);
        let app_permit = app_sem.try_acquire_owned().ok()?;
        let ws_sem = keyed_semaphore(&self.workspaces, workspace, self.per_workspace);
        let ws_permit = ws_sem.try_acquire_owned().ok()?;
        let global_permit = Arc::clone(&self.global).try_acquire_owned().ok()?;
        Some(DeliveryPermit { _global: global_permit, _workspace: ws_permit, _app: app_permit })
    }

    /// Number of free server-wide delivery slots right now.
    fn free(&self) -> usize {
        self.global.available_permits()
    }

    /// Workspaces currently using all of their delivery slots.
    fn full_workspaces(&self) -> Vec<WorkspaceId> {
        full_keys(&self.workspaces)
    }

    /// Apps currently using all of their delivery slots.
    fn full_apps(&self) -> Vec<BotAppId> {
        full_keys(&self.apps)
    }
}

/// Returns the live semaphore for `key` or inserts a fresh one with `limit` permits, pruning dead
/// entries.
fn keyed_semaphore<K: Copy + Eq + std::hash::Hash>(map: &Mutex<HashMap<K, Weak<Semaphore>>>, key: K, limit: usize) -> Arc<Semaphore> {
    let mut guard = map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.retain(|_, weak| weak.strong_count() > 0);
    if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
        return existing;
    }
    let sem = Arc::new(Semaphore::new(limit));
    guard.insert(key, Arc::downgrade(&sem));
    sem
}

/// Lists all keys whose live semaphore currently has zero available permits.
fn full_keys<K: Copy + Eq + std::hash::Hash>(map: &Mutex<HashMap<K, Weak<Semaphore>>>) -> Vec<K> {
    let guard = map.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.iter().filter(|(_, weak)| weak.upgrade().is_some_and(|sem| sem.available_permits() == 0)).map(|(&k, _)| k).collect()
}

/// Shared runtime handles for outgoing app event delivery on one server instance.
pub struct AppEventsRuntime {
    /// Configured timeouts, retries, grace windows, concurrency caps, and test loopback targets.
    options: AppEventsOptions,
    /// Shared rustls TLS connector built by `links::build_tls_connector`.
    tls: TlsConnector,
    /// Global, per-workspace, and per-app concurrency caps.
    limiter: DeliveryLimiter,
    /// Wakes the background worker promptly after subscriptions change or workspace logs grow.
    wake: Notify,
}

impl std::fmt::Debug for AppEventsRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppEventsRuntime").field("options", &self.options).field("limiter", &self.limiter).finish_non_exhaustive()
    }
}

impl AppEventsRuntime {
    /// Creates a new app events runtime from `options`.
    #[must_use]
    pub fn new(options: AppEventsOptions) -> Self {
        let limiter = DeliveryLimiter::new(options.max_concurrent_deliveries, options.max_workspace_deliveries, options.max_app_deliveries);
        Self { options, tls: build_tls_connector(), limiter, wake: Notify::new() }
    }

    /// Signals the local background worker that new event work may be ready.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// Returns the configured maximum age of an event that active subscriptions still need.
    #[must_use]
    pub fn max_delivery_age(&self) -> Duration {
        self.options.max_delivery_age
    }

    /// Finds the earliest future timestamp in `(now, cap)` when a head-of-line delivery can
    /// actually be claimed by this server under its current concurrency limits.
    ///
    /// Uses the same active-subscription, concurrency-capacity, and per-`(app_id, order_key)`
    /// head-of-line rules as `claim_deliveries`, so unclaimable rows (later events waiting behind
    /// a retrying head row, or rows belonging to a full workspace, app, or server) never cause the
    /// worker to spin.
    ///
    /// # Errors
    ///
    /// When Postgres fails.
    pub async fn next_pending_deadline(&self, db: &PgPool, now: Timestamp, cap: Timestamp) -> sqlx::Result<Option<Timestamp>> {
        if self.limiter.free() == 0 {
            return Ok(None);
        }
        let full_workspaces = self.limiter.full_workspaces();
        let full_apps = self.limiter.full_apps();
        let next: Option<jiff_sqlx::Timestamp> = sqlx::query_scalar(
            "select min(greatest(d.next_attempt_at, coalesce(d.lease_until, d.next_attempt_at)))
               from app_event_deliveries d
               join app_event_subscriptions s on s.app_id = d.app_id
               join apps a on a.id = s.app_id
              where s.paused_at is null
                and a.disabled_at is null
                and d.workspace_id <> all($3)
                and d.app_id <> all($4)
                and not exists (
                    select 1
                      from app_event_deliveries earlier
                     where earlier.app_id = d.app_id
                       and earlier.order_key = d.order_key
                       and (earlier.event_seq, earlier.event_type) < (d.event_seq, d.event_type)
                )
                and greatest(d.next_attempt_at, coalesce(d.lease_until, d.next_attempt_at)) > $1
                and greatest(d.next_attempt_at, coalesce(d.lease_until, d.next_attempt_at)) < $2",
        )
        .bind(jiff_sqlx::Timestamp::from(now))
        .bind(jiff_sqlx::Timestamp::from(cap))
        .bind(&full_workspaces)
        .bind(&full_apps)
        .fetch_one(db)
        .await?;
        Ok(next.map(|t| t.to_jiff()))
    }

    /// Builds a [`PostConfig`] snapshot from this runtime's options.
    fn post_config(&self, fail_on_large_body: bool) -> PostConfig {
        PostConfig {
            connect_timeout: self.options.connect_timeout,
            total_timeout: self.options.total_timeout,
            max_header_bytes: self.options.max_header_bytes,
            max_response_bytes: self.options.max_response_bytes,
            fail_on_large_body,
            allowed_loopback_targets: self.options.allowed_loopback_targets.clone(),
        }
    }

    /// Borrows this runtime's configured [`AppEventsOptions`].
    pub(super) fn options(&self) -> &AppEventsOptions {
        &self.options
    }

    /// Borrows the shared rustls [`TlsConnector`] used for outbound app requests.
    pub(super) fn tls(&self) -> &TlsConnector {
        &self.tls
    }

    /// Acquires global, per-workspace, and per-app concurrency permits for one outbound request,
    /// reusing the same limiter as outgoing event deliveries.
    pub(super) fn try_acquire(&self, workspace: WorkspaceId, app: BotAppId) -> Option<DeliveryPermit> {
        self.limiter.try_acquire(workspace, app)
    }

    /// Builds a [`PostConfig`] sized for synchronous slash command, interaction, and modal
    /// callbacks with the ~3-second [`AppEventsOptions::command_timeout`] deadline and a 128 KiB
    /// response cap (room for a 64 KiB block payload plus text).
    pub(super) fn interactive_post_config(&self) -> PostConfig {
        PostConfig {
            connect_timeout: self.options.connect_timeout.min(self.options.command_timeout),
            total_timeout: self.options.command_timeout,
            max_header_bytes: self.options.max_header_bytes,
            max_response_bytes: 128 * 1024,
            fail_on_large_body: true,
            allowed_loopback_targets: self.options.allowed_loopback_targets.clone(),
        }
    }
}

/// Registers the outgoing app-event RPC methods of [`rivet_core::apps`]. All are denied to bots.
#[must_use]
pub(super) fn routes(rpc: Rpc) -> Rpc {
    rpc.on(set_events).on(get_events).on(rotate_events_secret).on(test_events).on(set_events_paused).on(remove_events)
}

// -------------------------------------------------------------------------------------------------
// Signing, encryption, and Retry-After helpers
// -------------------------------------------------------------------------------------------------

/// Computes one `v1=<64 lowercase hex>` HMAC-SHA256 signature over `v1:{timestamp}:{body}`.
#[must_use]
pub(crate) fn sign_body(secret: &Secret, timestamp: i64, body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.expose().as_bytes());
    let mut ctx = hmac::Context::with_key(&key);
    ctx.update(b"v1:");
    ctx.update(timestamp.to_string().as_bytes());
    ctx.update(b":");
    ctx.update(body);
    let tag = ctx.sign();
    let mut out = String::with_capacity(3 + tag.as_ref().len() * 2);
    out.push_str("v1=");
    for byte in tag.as_ref() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Builds signed HTTP headers (`X-Rivet-Timestamp`, `X-Rivet-Signature`, and optional
/// `X-Rivet-Event-Id`) for one outbound callback.
pub(super) fn build_signed_headers(
    secrets: &[Secret],
    timestamp: i64,
    body: &[u8],
    event_id: Option<AppEventId>,
) -> Result<Vec<(HeaderName, HeaderValue)>> {
    let sig_header = secrets.iter().map(|secret| sign_body(secret, timestamp, body)).collect::<Vec<_>>().join(",");
    let mut headers = Vec::with_capacity(3);
    headers.push((
        HeaderName::from_static(APP_EVENT_TIMESTAMP_HEADER),
        HeaderValue::from_str(&timestamp.to_string()).map_err(|_| anyhow::anyhow!("invalid timestamp header"))?,
    ));
    headers.push((
        HeaderName::from_static(APP_EVENT_SIGNATURE_HEADER),
        HeaderValue::from_str(&sig_header).map_err(|_| anyhow::anyhow!("invalid signature header"))?,
    ));
    if let Some(id) = event_id {
        headers.push((
            HeaderName::from_static(APP_EVENT_ID_HEADER),
            HeaderValue::from_str(&id.to_string()).map_err(|_| anyhow::anyhow!("invalid event ID header"))?,
        ));
    }
    Ok(headers)
}

/// Encrypts `secret` with `RIVET_SECRET_KEY` when configured, or stores raw UTF-8 bytes when unset.
fn encrypt_secret(app: &App, app_id: BotAppId, slot: &[u8], secret: &Secret) -> Result<(Vec<u8>, bool)> {
    match &app.secret_key {
        Some(key) => Ok((key.encrypt_app_event_secret(app_id, slot, secret.expose().as_bytes())?, true)),
        None => Ok((secret.expose().as_bytes().to_vec(), false)),
    }
}

/// Decrypts a stored signing secret blob, verifying its AAD when encrypted.
fn decrypt_secret(app: &App, app_id: BotAppId, slot: &[u8], blob: &[u8], encrypted: bool) -> Result<Secret> {
    let raw = if encrypted {
        let key =
            app.secret_key.as_ref().ok_or_else(|| anyhow::anyhow!("RIVET_SECRET_KEY is required to decrypt stored app event secrets"))?;
        key.decrypt_app_event_secret(app_id, slot, blob)?
    } else {
        blob.to_vec()
    };
    let text = String::from_utf8(raw).map_err(|_| anyhow::anyhow!("stored app event secret is not valid UTF-8"))?;
    Ok(Secret::new(text))
}

/// Stored signing secret columns loaded from `app_event_secrets`.
#[derive(sqlx::FromRow)]
struct SecretRow {
    /// Current secret ciphertext or raw bytes.
    signing_secret: Vec<u8>,
    /// Whether `signing_secret` is encrypted with `RIVET_SECRET_KEY`.
    signing_secret_encrypted: bool,
    /// Previous secret ciphertext or raw bytes during a rotation window.
    previous_secret: Option<Vec<u8>>,
    /// Whether `previous_secret` is encrypted with `RIVET_SECRET_KEY`.
    previous_secret_encrypted: bool,
    /// Expiry timestamp of `previous_secret`.
    previous_expires_at: Option<jiff_sqlx::Timestamp>,
}

/// Loads all currently active signing secrets for `app_id` at `now` (current first, then previous
/// when inside its rotation grace window).
pub(super) async fn load_active_secrets(app: &App, db: &mut PgConnection, app_id: BotAppId, now: Timestamp) -> Result<Option<Vec<Secret>>> {
    let row: Option<SecretRow> = sqlx::query_as(
        "select signing_secret, signing_secret_encrypted, previous_secret, previous_secret_encrypted, previous_expires_at
           from app_event_secrets
          where app_id = $1",
    )
    .bind(app_id)
    .fetch_optional(db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let current = decrypt_secret(app, app_id, AAD_CURRENT, &row.signing_secret, row.signing_secret_encrypted)?;
    let mut secrets = vec![current];
    if let (Some(prev), Some(expires_at)) = (row.previous_secret, row.previous_expires_at)
        && now < expires_at.to_jiff()
    {
        secrets.push(decrypt_secret(app, app_id, AAD_PREVIOUS, &prev, row.previous_secret_encrypted)?);
    }
    Ok(Some(secrets))
}

/// Ensures `app_id` has an active signing secret in `app_event_secrets`, creating one inside the
/// caller's transaction if absent and returning the newly created secret once.
pub(super) async fn ensure_signing_secret(
    app: &App,
    db: &mut PgConnection,
    workspace: WorkspaceId,
    app_id: BotAppId,
    now: Timestamp,
) -> Result<Option<Secret>> {
    let has_secret: bool =
        sqlx::query_scalar("select exists(select from app_event_secrets where app_id = $1)").bind(app_id).fetch_one(&mut *db).await?;
    if has_secret {
        return Ok(None);
    }
    let fresh = new_token("rves");
    let (stored, encrypted) = encrypt_secret(app, app_id, AAD_CURRENT, &fresh)?;
    sqlx::query(
        "insert into app_event_secrets (app_id, workspace_id, signing_secret, signing_secret_encrypted, rotated_at)
         values ($1, $2, $3, $4, $5)",
    )
    .bind(app_id)
    .bind(workspace)
    .bind(&stored)
    .bind(encrypted)
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(db)
    .await?;
    Ok(Some(fresh))
}

/// Parses an HTTP `Retry-After` header value as either delay-seconds or an RFC 2822 / IMF-fixdate
/// timestamp relative to `now`.
pub(crate) fn parse_retry_after(raw: &str, now: Timestamp) -> Option<Duration> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(dt) = jiff::fmt::rfc2822::parse(trimmed) {
        let diff = dt.timestamp().duration_since(now);
        return Some(Duration::try_from(diff).unwrap_or(Duration::ZERO));
    }
    None
}

/// Computes the next retry delay for 1-based failed `attempt`, combining exponential backoff with
/// random equal jitter `[base/2, base]` and honouring any valid `Retry-After` header up to
/// `options.max_retry_after`.
///
/// The cap applies only to the receiver's header, so a low cap never shortens the backoff.
fn next_retry_delay(options: &AppEventsOptions, attempt: u32, retry_after: Option<&str>, now: Timestamp) -> Duration {
    let shift = attempt.saturating_sub(1).min(20);
    let factor = 1u32.checked_shl(shift).unwrap_or(u32::MAX);
    let base = options.retry_base_delay.saturating_mul(factor).min(options.retry_max_delay);
    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    let jittered = if base_ms <= 1 {
        base
    } else {
        let half = base_ms / 2;
        Duration::from_millis(rand::random_range(half..=base_ms))
    };
    match retry_after.and_then(|raw| parse_retry_after(raw, now)) {
        Some(hint) => jittered.max(hint.min(options.max_retry_after)),
        None => jittered,
    }
}

// -------------------------------------------------------------------------------------------------
// Database row conversions
// -------------------------------------------------------------------------------------------------

/// One row read from `app_event_subscriptions`.
#[derive(Debug, sqlx::FromRow)]
struct SubscriptionRow {
    /// Owning app ID.
    app_id: BotAppId,
    /// Verified destination URL.
    url: String,
    /// Stored event-type strings.
    events: Vec<String>,
    /// Consecutive failed attempts since the last success.
    consecutive_failures: i32,
    /// Pause timestamp, or `None` while active.
    paused_at: Option<jiff_sqlx::Timestamp>,
    /// Short pause explanation, if paused.
    pause_reason: Option<String>,
    /// When the current URL passed ownership verification.
    verified_at: jiff_sqlx::Timestamp,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last modification timestamp.
    updated_at: jiff_sqlx::Timestamp,
}

impl From<SubscriptionRow> for EventSubscription {
    fn from(row: SubscriptionRow) -> Self {
        let events = normalize_event_types(&row.events.iter().filter_map(|s| s.parse::<AppEventType>().ok()).collect::<Vec<_>>());
        Self {
            app: row.app_id,
            url: row.url,
            events,
            paused: row.paused_at.is_some(),
            paused_at: row.paused_at.map(|t| t.to_jiff()),
            pause_reason: row.pause_reason,
            consecutive_failures: u32::try_from(row.consecutive_failures).unwrap_or(0),
            verified_at: row.verified_at.to_jiff(),
            created_at: row.created_at.to_jiff(),
            updated_at: row.updated_at.to_jiff(),
        }
    }
}

/// One row read from `app_event_delivery_history`.
#[derive(Debug, sqlx::FromRow)]
struct HistoryRow {
    /// Event or test delivery ID.
    event_id: AppEventId,
    /// Event type name.
    event_type: String,
    /// One-based attempt number.
    attempt: i32,
    /// Whether the receiver answered HTTP 2xx.
    succeeded: bool,
    /// HTTP status code if a response arrived.
    status_code: Option<i16>,
    /// Static failure label on error.
    error: Option<String>,
    /// Round-trip duration in milliseconds.
    duration_ms: i32,
    /// Completion timestamp.
    attempted_at: jiff_sqlx::Timestamp,
}

impl From<HistoryRow> for EventDeliveryRecord {
    fn from(row: HistoryRow) -> Self {
        Self {
            event_id: row.event_id,
            event_type: row.event_type,
            attempt: u32::try_from(row.attempt).unwrap_or(1),
            succeeded: row.succeeded,
            status_code: row.status_code.and_then(|c| u16::try_from(c).ok()),
            error: row.error,
            duration_ms: u32::try_from(row.duration_ms).unwrap_or(0),
            attempted_at: row.attempted_at.to_jiff(),
        }
    }
}

/// Checks that `target` is enabled and holds every scope required by `events`.
fn check_app_ready_for_events(target: &AppRow, events: &[AppEventType]) -> Result<()> {
    if target.disabled_at.is_some() {
        return Err(ApiError::conflict("Enable the app before configuring outgoing events.").into());
    }
    let scopes = BotScopes::from_strings(&target.scopes);
    for &event_type in events {
        let required = event_type.required_scope();
        if !scopes.contains(required) {
            return Err(ApiError::forbidden(format!(
                "Grant the {} scope to this app before subscribing to {}.",
                required.as_str(),
                event_type.as_str()
            ))
            .into());
        }
    }
    Ok(())
}

/// Converts normalized [`AppEventType`]s into database text strings.
fn event_type_strings(events: &[AppEventType]) -> Vec<String> {
    events.iter().map(|e| e.as_str().to_owned()).collect()
}

/// Sends a signed [`AppEventRequest::UrlVerification`] challenge to `url` and confirms the receiver
/// returns HTTP 2xx with JSON `{"challenge": "<exact_challenge>"}`. Never leaks the URL or remote
/// response body in errors or logs.
async fn verify_url_challenge(
    app: &App,
    workspace_id: WorkspaceId,
    app_id: BotAppId,
    url: &str,
    secrets: &[Secret],
    now: Timestamp,
) -> Result<()> {
    let challenge = new_token("rvc");
    let request_body = AppEventRequest::UrlVerification {
        schema_version: APP_EVENT_SCHEMA_VERSION,
        workspace_id,
        app_id,
        challenge: challenge.expose().to_owned(),
    };
    let body = Bytes::from(serde_json::to_vec(&request_body).map_err(|_| anyhow::anyhow!("couldn't encode challenge JSON"))?);
    let headers = build_signed_headers(secrets, now.as_second(), &body, None)?;
    let config = app.app_events.post_config(true);

    let response = post_json(url, body, &headers, &app.app_events.tls, &config).await.map_err(|reason| {
        tracing::debug!(%workspace_id, %app_id, reason = reason.as_str(), "app event URL challenge failed");
        ApiError::invalid(challenge_failure_message(reason))
    })?;

    if !response.status.is_success() {
        return Err(ApiError::invalid(format!(
            "The event URL answered HTTP {} to the verification challenge. Answer 200 OK with the challenge token.",
            response.status.as_u16()
        ))
        .into());
    }

    let parsed: ChallengeResponse = serde_json::from_slice(&response.body).map_err(|_| {
        ApiError::invalid("The event URL didn't answer with JSON containing the challenge field. Return {\"challenge\": \"...\"}.")
    })?;
    let expected = challenge.expose().as_bytes();
    let got = parsed.challenge.as_bytes();
    if expected.len() != got.len() || !bool::from(expected.ct_eq(got)) {
        return Err(ApiError::invalid("The event URL returned the wrong challenge token. Echo the exact challenge value.").into());
    }
    Ok(())
}

/// Maps a [`FetchFailure`] during URL verification into a safe, plain-English error sentence that
/// never exposes the URL or resolved IP addresses.
pub(super) fn challenge_failure_message(reason: FetchFailure) -> &'static str {
    match reason {
        FetchFailure::InvalidUrl => "Enter a valid HTTPS event URL without credentials or a custom port.",
        FetchFailure::DisallowedAddress => "That event URL points to a private or internal address. Use a public HTTPS host.",
        FetchFailure::DnsFailed => "Couldn't resolve the event URL's host name. Check the address and try again.",
        FetchFailure::RedirectFailed => "The event URL redirected across hosts or used an unsupported redirect. Use the final HTTPS URL.",
        FetchFailure::TimedOut => "The event URL timed out during verification. Answer the challenge within a few seconds.",
        FetchFailure::HeadersTooLarge | FetchFailure::BodyTooLarge => {
            "The event URL's verification response was too large. Return only the JSON challenge object."
        }
        FetchFailure::HttpStatus | FetchFailure::UnsupportedContentType | FetchFailure::InvalidEncoding | FetchFailure::Transport => {
            "Couldn't reach the event URL to verify it. Check that the server accepts HTTPS POST requests."
        }
    }
}

// -------------------------------------------------------------------------------------------------
// RPC handlers
// -------------------------------------------------------------------------------------------------

/// Handles `apps.setEvents`: validates URL and scopes, verifies any new or changed URL with a
/// signed challenge outside any database lock, and saves the subscription.
async fn set_events(app: App, actor: Actor, req: SetEvents) -> Result<SetEventsOutput> {
    let events = normalize_event_types(&req.events);
    if events.is_empty() {
        return Err(ApiError::invalid("Choose at least one event type to subscribe to.").into());
    }
    let validated_url = validate_https_url(req.url.trim(), &app.app_events.options.allowed_loopback_targets)
        .map_err(|reason| ApiError::invalid(challenge_failure_message(reason)))?;
    let url = String::from(validated_url);

    // 1. Pre-check permissions, scopes, existing subscription, and signing secret in a read snapshot.
    let (need_challenge, signing_secrets, generated_secret) = {
        let mut tx = app.snapshot().await?;
        let now = app.now();
        let actor = actor.refresh(&mut tx, now).await?;
        require_manage_apps(&mut tx, &actor).await?;
        let target = fetch_app(&mut tx, actor.workspace, req.app).await?;
        require_can_manage_app(&actor, &target)?;
        check_app_ready_for_events(&target, &events)?;

        let existing_url: Option<String> =
            sqlx::query_scalar("select url from app_event_subscriptions where app_id = $1 and workspace_id = $2")
                .bind(target.id)
                .bind(actor.workspace)
                .fetch_optional(&mut *tx)
                .await?;
        let need_challenge = existing_url.as_deref() != Some(url.as_str());

        let existing_secrets = load_active_secrets(&app, &mut tx, target.id, now).await?;
        tx.commit().await?;

        match existing_secrets {
            Some(secrets) => (need_challenge, secrets, None),
            None => {
                let fresh = new_token("rves");
                (need_challenge, vec![fresh.clone()], Some(fresh))
            }
        }
    };

    // 2. Verify ownership of a new or changed URL with no database transaction or lock held.
    if need_challenge {
        verify_url_challenge(&app, actor.workspace, req.app, &url, &signing_secrets, app.now()).await?;
    }

    // 3. Re-check permissions and scopes inside a workspace `Change` and save atomically.
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let event_names = event_type_strings(&events);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let target = fetch_app(change.db(), actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;
    check_app_ready_for_events(&target, &events)?;

    // Global lock order: `workspaces` (via `Change`) -> `app_event_subscriptions` ->
    // `app_event_deliveries` -> `app_event_secrets`.
    let existing_url: Option<String> =
        sqlx::query_scalar("select url from app_event_subscriptions where app_id = $1 and workspace_id = $2 for update")
            .bind(target.id)
            .bind(actor.workspace)
            .fetch_optional(change.db())
            .await?;
    if !need_challenge && existing_url.as_deref() != Some(url.as_str()) {
        return Err(ApiError::conflict("This app's event URL changed while updating the subscription. Try again.").into());
    }
    let url_changed = existing_url.as_deref().is_some_and(|old| old != url.as_str());

    let cursor_seq = change.position();
    let row: SubscriptionRow = sqlx::query_as(
        "insert into app_event_subscriptions (
             app_id, workspace_id, url, version, events, cursor_seq, verified_at, created_at, updated_at
         )
         values ($1, $2, $3, 1, $4, $5, $6, $6, $6)
         on conflict (app_id) do update
            set url = excluded.url,
                version = case when app_event_subscriptions.url <> excluded.url then app_event_subscriptions.version + 1 else app_event_subscriptions.version end,
                events = excluded.events,
                verified_at = case when app_event_subscriptions.url <> excluded.url then excluded.verified_at else app_event_subscriptions.verified_at end,
                consecutive_failures = case when app_event_subscriptions.url <> excluded.url then 0 else app_event_subscriptions.consecutive_failures end,
                updated_at = excluded.updated_at
         returning app_id, url, events, consecutive_failures, paused_at, pause_reason, verified_at, created_at, updated_at",
    )
    .bind(target.id)
    .bind(actor.workspace)
    .bind(&url)
    .bind(&event_names)
    .bind(cursor_seq)
    .bind(now_sql)
    .fetch_one(change.db())
    .await?;

    if url_changed {
        // Release active leases for the previous URL so pending deliveries move to the new URL
        // immediately, while bumping `version` above fences any late response for the old URL.
        sqlx::query("update app_event_deliveries set lease_until = null, lease_token = null where app_id = $1 and lease_until is not null")
            .bind(target.id)
            .execute(change.db())
            .await?;
    }

    let has_secret: bool =
        sqlx::query_scalar("select exists(select from app_event_secrets where app_id = $1)").bind(target.id).fetch_one(change.db()).await?;
    if let Some(ref fresh) = generated_secret {
        if has_secret {
            return Err(ApiError::conflict("This app's signing secret changed while verifying the URL. Try again.").into());
        }
        let (stored, encrypted) = encrypt_secret(&app, target.id, AAD_CURRENT, fresh)?;
        sqlx::query(
            "insert into app_event_secrets (app_id, workspace_id, signing_secret, signing_secret_encrypted, rotated_at)
             values ($1, $2, $3, $4, $5)",
        )
        .bind(target.id)
        .bind(actor.workspace)
        .bind(&stored)
        .bind(encrypted)
        .bind(now_sql)
        .execute(change.db())
        .await?;
    } else if !has_secret {
        return Err(ApiError::conflict("This app's signing secret changed while verifying the URL. Try again.").into());
    }

    // Never write the receiver URL or signing secret into the audit log.
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.events_configured",
        "app",
        Some(target.id.0),
        json!({ "events": events, "url_changed": need_challenge }),
        now,
    )
    .await?;
    change.commit().await?;
    app.app_events.wake();

    Ok(SetEventsOutput { subscription: row.into(), signing_secret: generated_secret })
}

/// Handles `apps.getEvents`: returns the app's event subscription, secret rotation metadata, and
/// recent delivery history. Never returns signing secrets or payload bodies.
async fn get_events(app: App, actor: Actor, req: GetEvents) -> Result<GetEventsOutput> {
    let limit = i64::from(req.delivery_limit.unwrap_or(DEFAULT_DELIVERY_HISTORY_LIMIT).clamp(1, MAX_DELIVERY_HISTORY_LIMIT));
    let now = app.now();
    let mut tx = app.snapshot().await?;
    let actor = actor.refresh(&mut tx, now).await?;
    require_manage_apps(&mut tx, &actor).await?;
    let target = fetch_app(&mut tx, actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;

    let sub: Option<SubscriptionRow> = sqlx::query_as(
        "select app_id, url, events, consecutive_failures, paused_at, pause_reason, verified_at, created_at, updated_at
           from app_event_subscriptions
          where app_id = $1 and workspace_id = $2",
    )
    .bind(target.id)
    .bind(actor.workspace)
    .fetch_optional(&mut *tx)
    .await?;

    let secret_meta: Option<(jiff_sqlx::Timestamp, Option<jiff_sqlx::Timestamp>)> =
        sqlx::query_as("select rotated_at, previous_expires_at from app_event_secrets where app_id = $1 and workspace_id = $2")
            .bind(target.id)
            .bind(actor.workspace)
            .fetch_optional(&mut *tx)
            .await?;

    let history: Vec<HistoryRow> = sqlx::query_as(
        "select event_id, event_type, attempt, succeeded, status_code, error, duration_ms, attempted_at
           from app_event_delivery_history
          where app_id = $1 and workspace_id = $2
          order by id desc
          limit $3",
    )
    .bind(target.id)
    .bind(actor.workspace)
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;

    let (has_signing_secret, secret_rotated_at, previous_secret_expires_at) = match secret_meta {
        Some((rotated, prev_exp)) => (true, Some(rotated.to_jiff()), prev_exp.map(|t| t.to_jiff()).filter(|&exp| exp > now)),
        None => (false, None, None),
    };
    Ok(GetEventsOutput {
        subscription: sub.map(Into::into),
        has_signing_secret,
        secret_rotated_at,
        previous_secret_expires_at,
        deliveries: history.into_iter().map(Into::into).collect(),
    })
}

/// Handles `apps.rotateEventsSecret`: generates a new signing secret, retaining the prior secret
/// for a short overlap window so receivers can rotate without downtime.
async fn rotate_events_secret(app: App, actor: Actor, req: RotateEventsSecret) -> Result<RotatedEventsSecret> {
    let fresh = new_token("rves");
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let target = fetch_app(change.db(), actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;
    if target.disabled_at.is_some() {
        return Err(ApiError::conflict("Enable the app before rotating its event signing secret.").into());
    }

    let existing: Option<(Vec<u8>, bool)> =
        sqlx::query_as("select signing_secret, signing_secret_encrypted from app_event_secrets where app_id = $1 for update")
            .bind(target.id)
            .fetch_optional(change.db())
            .await?;

    let (new_blob, new_enc) = encrypt_secret(&app, target.id, AAD_CURRENT, &fresh)?;
    let previous_expires_at = if let Some((old_blob, old_enc)) = existing {
        // Re-encrypt the outgoing current secret under `AAD_PREVIOUS` so the two slots remain
        // cryptographically separated.
        let old_plain = decrypt_secret(&app, target.id, AAD_CURRENT, &old_blob, old_enc)?;
        let (prev_blob, prev_enc) = encrypt_secret(&app, target.id, AAD_PREVIOUS, &old_plain)?;
        let expires = add_duration(now, app.app_events.options.secret_rotation_grace);
        sqlx::query(
            "update app_event_secrets
                set signing_secret = $2,
                    signing_secret_encrypted = $3,
                    previous_secret = $4,
                    previous_secret_encrypted = $5,
                    previous_expires_at = $6,
                    rotated_at = $7
              where app_id = $1",
        )
        .bind(target.id)
        .bind(&new_blob)
        .bind(new_enc)
        .bind(&prev_blob)
        .bind(prev_enc)
        .bind(jiff_sqlx::Timestamp::from(expires))
        .bind(now_sql)
        .execute(change.db())
        .await?;
        Some(expires)
    } else {
        sqlx::query(
            "insert into app_event_secrets (app_id, workspace_id, signing_secret, signing_secret_encrypted, rotated_at)
             values ($1, $2, $3, $4, $5)",
        )
        .bind(target.id)
        .bind(actor.workspace)
        .bind(&new_blob)
        .bind(new_enc)
        .bind(now_sql)
        .execute(change.db())
        .await?;
        None
    };

    // Never log any signing secret or its ciphertext in the audit log.
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.events_secret_rotated",
        "app",
        Some(target.id.0),
        json!({ "rotated_existing": previous_expires_at.is_some() }),
        now,
    )
    .await?;
    change.commit().await?;

    Ok(RotatedEventsSecret { secret: fresh, rotated_at: now, previous_expires_at })
}

/// Handles `apps.testEvents`: sends one signed synthetic `test` request outside any database lock
/// and records the result in delivery history and the audit log.
async fn test_events(app: App, actor: Actor, req: TestEvents) -> Result<TestEventsOutput> {
    let (url, secrets) = {
        let now = app.now();
        let mut tx = app.snapshot().await?;
        let actor = actor.refresh(&mut tx, now).await?;
        require_manage_apps(&mut tx, &actor).await?;
        let target = fetch_app(&mut tx, actor.workspace, req.app).await?;
        require_can_manage_app(&actor, &target)?;
        if target.disabled_at.is_some() {
            return Err(ApiError::conflict("Enable the app before testing event delivery.").into());
        }
        let url: Option<String> = sqlx::query_scalar("select url from app_event_subscriptions where app_id = $1 and workspace_id = $2")
            .bind(target.id)
            .bind(actor.workspace)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(url) = url else {
            return Err(ApiError::not_found("This app doesn't have an event subscription.").into());
        };
        let secrets = load_active_secrets(&app, &mut tx, target.id, now)
            .await?
            .ok_or_else(|| anyhow::anyhow!("event subscription is missing its signing secret"))?;
        tx.commit().await?;
        (url, secrets)
    };

    let now = app.now();
    let event_id = AppEventId::new();
    let payload = AppEventRequest::Test {
        schema_version: APP_EVENT_SCHEMA_VERSION,
        event_id,
        workspace_id: actor.workspace,
        app_id: req.app,
        occurred_at: now,
    };
    let body = Bytes::from(serde_json::to_vec(&payload).map_err(|_| anyhow::anyhow!("couldn't encode test event JSON"))?);
    let headers = build_signed_headers(&secrets, now.as_second(), &body, Some(event_id))?;
    let config = app.app_events.post_config(false);

    let started = Instant::now();
    let outcome = post_json(&url, body, &headers, &app.app_events.tls, &config).await;
    let duration_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);

    let (ok, status_code, error_label) = match outcome {
        Ok(resp) if resp.status.is_success() => (true, Some(resp.status.as_u16()), None),
        Ok(resp) => (false, Some(resp.status.as_u16()), Some("http_status".to_owned())),
        Err(reason) => (false, None, Some(reason.as_str().to_owned())),
    };

    let finished_at = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    record_history(
        change.db(),
        actor.workspace,
        req.app,
        event_id,
        "test",
        1,
        ok,
        status_code,
        error_label.as_deref(),
        duration_ms,
        finished_at,
    )
    .await?;
    record_audit(
        &mut change,
        actor.workspace,
        actor.member,
        "app.events_tested",
        "app",
        Some(req.app.0),
        json!({ "ok": ok, "status_code": status_code, "duration_ms": duration_ms }),
        finished_at,
    )
    .await?;
    change.commit().await?;

    Ok(TestEventsOutput { event_id, ok, status_code, duration_ms, error: error_label })
}

/// Handles `apps.setEventsPaused`: pauses or resumes outgoing event delivery for an app.
async fn set_events_paused(app: App, actor: Actor, req: SetEventsPaused) -> Result<EventSubscription> {
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);

    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let target = fetch_app(change.db(), actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;

    let existing: Option<SubscriptionRow> = sqlx::query_as(
        "select app_id, url, events, consecutive_failures, paused_at, pause_reason, verified_at, created_at, updated_at
           from app_event_subscriptions
          where app_id = $1 and workspace_id = $2
          for update",
    )
    .bind(target.id)
    .bind(actor.workspace)
    .fetch_optional(change.db())
    .await?;
    let Some(existing) = existing else {
        return Err(ApiError::not_found("This app doesn't have an event subscription.").into());
    };

    if !req.paused && target.disabled_at.is_some() {
        return Err(ApiError::conflict("Enable the app before resuming event delivery.").into());
    }

    let was_paused = existing.paused_at.is_some();
    if was_paused == req.paused {
        return Ok(existing.into());
    }

    let updated: SubscriptionRow = if req.paused {
        sqlx::query_as(
            "update app_event_subscriptions
                set paused_at = $2,
                    pause_reason = 'Paused by an app manager.',
                    paused_by = $3,
                    updated_at = $2
              where app_id = $1
             returning app_id, url, events, consecutive_failures, paused_at, pause_reason, verified_at, created_at, updated_at",
        )
        .bind(target.id)
        .bind(now_sql)
        .bind(actor.member)
        .fetch_one(change.db())
        .await?
    } else {
        // Release any delayed retry timestamps on unleased queued rows so resuming delivers promptly.
        sqlx::query(
            "update app_event_deliveries
                set next_attempt_at = least(next_attempt_at, $2)
              where app_id = $1 and lease_until is null",
        )
        .bind(target.id)
        .bind(now_sql)
        .execute(change.db())
        .await?;
        sqlx::query_as(
            "update app_event_subscriptions
                set paused_at = null,
                    pause_reason = null,
                    paused_by = null,
                    consecutive_failures = 0,
                    updated_at = $2
              where app_id = $1
             returning app_id, url, events, consecutive_failures, paused_at, pause_reason, verified_at, created_at, updated_at",
        )
        .bind(target.id)
        .bind(now_sql)
        .fetch_one(change.db())
        .await?
    };

    let action = if req.paused { "app.events_paused" } else { "app.events_resumed" };
    record_audit(&mut change, actor.workspace, actor.member, action, "app", Some(target.id.0), json!({ "paused": req.paused }), now)
        .await?;
    change.commit().await?;
    if !req.paused {
        app.app_events.wake();
    }
    Ok(updated.into())
}

/// Handles `apps.removeEvents`: removes an app's subscription, queued deliveries, and signing secret.
async fn remove_events(app: App, actor: Actor, req: RemoveEvents) -> Result<Empty> {
    let now = app.now();
    let (mut change, actor) = Change::begin(&app, actor).await?;
    require_manage_apps(change.db(), &actor).await?;
    let target = fetch_app(change.db(), actor.workspace, req.app).await?;
    require_can_manage_app(&actor, &target)?;

    let removed_sub = sqlx::query("delete from app_event_subscriptions where app_id = $1 and workspace_id = $2")
        .bind(target.id)
        .bind(actor.workspace)
        .execute(change.db())
        .await?
        .rows_affected();
    // Keep the shared signing secret if the app still uses slash commands or an interaction URL.
    let still_needs_secret: bool = sqlx::query_scalar(
        "select exists(select 1 from app_commands where app_id = $1)
             or exists(select 1 from app_interactions where app_id = $1)",
    )
    .bind(target.id)
    .fetch_one(change.db())
    .await?;
    let removed_secret = if still_needs_secret {
        0
    } else {
        sqlx::query("delete from app_event_secrets where app_id = $1 and workspace_id = $2")
            .bind(target.id)
            .bind(actor.workspace)
            .execute(change.db())
            .await?
            .rows_affected()
    };

    if removed_sub > 0 || removed_secret > 0 {
        record_audit(&mut change, actor.workspace, actor.member, "app.events_removed", "app", Some(target.id.0), json!({}), now).await?;
    }
    change.commit().await?;
    Ok(Empty {})
}

// -------------------------------------------------------------------------------------------------
// Background worker: ingest cursor -> ordered outbox -> live-checked signed HTTPS delivery
// -------------------------------------------------------------------------------------------------

/// Runs the background outgoing app events worker until the database closes or the server drains.
pub(crate) async fn run_worker(app: App) {
    let _worker_guard = app.drain.track_worker();
    let mut bus_notices = app.bus.listen();
    let mut last_sweep = app.now();

    loop {
        if app.db.is_closed() || app.drain.is_stopping() {
            return;
        }
        // Enable the wake future before checking capacity, claiming, or computing the next
        // deadline so a worker task dropping its permit mid-pass can never cause a lost wake-up.
        let woken = app.app_events.wake.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();

        let now = app.now();

        let ingest_more = match ingest_subscriptions(&app, now).await {
            Ok(more) => more,
            Err(error) => {
                if app.db.is_closed() || app.drain.is_stopping() {
                    return;
                }
                app.metrics.record_worker_run(Worker::AppEvents, false);
                tracing::warn!(%error, "app events ingest pass failed");
                false
            }
        };

        if let Ok(oldest_due) = oldest_due_delivery_age(&app, now).await {
            app.metrics.set_worker_oldest_due_age(Worker::AppEvents, oldest_due);
        }

        let room = app.app_events.limiter.free().min(CLAIM_BATCH);
        let claimed = match claim_deliveries(&app, now, room).await {
            Ok(rows) => rows,
            Err(error) => {
                if app.db.is_closed() || app.drain.is_stopping() {
                    return;
                }
                app.metrics.record_worker_run(Worker::AppEvents, false);
                tracing::warn!(%error, "app events worker failed to claim deliveries");
                let retry_at = add_duration(app.now(), app.app_events.options.poll_interval);
                wait_for_next_cycle(&app, &mut bus_notices, woken, retry_at).await;
                continue;
            }
        };

        let claimed_count = claimed.len();
        for delivery in claimed {
            let Some(permit) = app.app_events.limiter.try_acquire(delivery.workspace_id, delivery.app_id) else {
                let _ = release_lease(&app, delivery.id, delivery.lease_token).await;
                continue;
            };
            let app_clone = app.clone();
            let job_guard = app.drain.track_worker();
            tokio::spawn(async move {
                let _job_guard = job_guard;
                let span = tracing::info_span!("worker.run", worker = Worker::AppEvents.as_str());
                match process_delivery(&app_clone, delivery).instrument(span).await {
                    Ok(()) => app_clone.metrics.record_worker_run(Worker::AppEvents, true),
                    Err(error) => {
                        if !app_clone.db.is_closed() {
                            app_clone.metrics.record_worker_run(Worker::AppEvents, false);
                            tracing::warn!(%error, "app event delivery failed unexpectedly");
                        }
                    }
                }
                drop(permit);
                app_clone.app_events.wake();
            });
        }

        if now.duration_since(last_sweep) >= SignedDuration::try_from(SECRET_SWEEP_INTERVAL).unwrap_or(SignedDuration::from_secs(600)) {
            last_sweep = now;
            let _ = sweep_expired_previous_secrets(&app, now).await;
            let _ = super::commands::sweep_expired(&app, now).await;
        }

        if ingest_more || (claimed_count > 0 && claimed_count >= room) {
            continue;
        }

        let default_next = add_duration(now, app.app_events.options.poll_interval);
        let next_wake = match app.app_events.next_pending_deadline(&app.db, now, default_next).await {
            Ok(Some(earlier)) if earlier < default_next => earlier,
            _ => default_next,
        };
        wait_for_next_cycle(&app, &mut bus_notices, woken, next_wake).await;
    }
}

/// Waits until shutdown, an explicit wake signal (`woken`, already enabled before the pass), a
/// `Notice::Grew` bus notice, or `deadline`.
async fn wait_for_next_cycle(
    app: &App,
    bus_notices: &mut broadcast::Receiver<Notice>,
    mut woken: std::pin::Pin<&mut Notified<'_>>,
    deadline: Timestamp,
) {
    loop {
        tokio::select! {
            biased;
            () = app.drain.wait_stopping() => return,
            () = &mut woken => return,
            notice = bus_notices.recv() => {
                match notice {
                    Ok(Notice::Grew { .. }) | Err(broadcast::error::RecvError::Lagged(_)) => return,
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Closed) => {
                        tokio::select! {
                            biased;
                            () = app.drain.wait_stopping() => return,
                            () = &mut woken => return,
                            () = app.clock.sleep_until(deadline) => return,
                        }
                    }
                }
            }
            () = app.clock.sleep_until(deadline) => return,
        }
    }
}

/// Active subscription candidate whose `cursor_seq` lags behind its workspace's `event_seq`.
#[derive(Debug, sqlx::FromRow)]
struct LaggingSubscription {
    /// Subscription app ID.
    app_id: BotAppId,
    /// Owning workspace ID.
    workspace_id: WorkspaceId,
}

/// Advances cursors for active subscriptions lagging behind `workspaces.event_seq`, materializing
/// matching candidate deliveries into `app_event_deliveries`.
///
/// Workspaces with no active subscriptions are never scanned.
async fn ingest_subscriptions(app: &App, now: Timestamp) -> Result<bool> {
    let subs: Vec<LaggingSubscription> = sqlx::query_as(
        "select s.app_id, s.workspace_id
           from app_event_subscriptions s
           join apps a on a.id = s.app_id
           join workspaces w on w.id = s.workspace_id
          where s.paused_at is null
            and a.disabled_at is null
            and w.event_seq > s.cursor_seq
          order by s.cursor_seq asc
          limit $1",
    )
    .bind(INGEST_SUBS_BATCH)
    .fetch_all(&app.db)
    .await?;

    let mut more = subs.len() >= usize::try_from(INGEST_SUBS_BATCH).unwrap_or(usize::MAX);
    for sub in subs {
        if app.drain.is_stopping() {
            return Ok(false);
        }
        if ingest_one_subscription(app, sub.app_id, sub.workspace_id, now).await? {
            more = true;
        }
    }
    Ok(more)
}

/// Locked subscription state read inside one short ingest transaction.
#[derive(Debug, sqlx::FromRow)]
struct LockedSub {
    /// App's bot member ID (used to drop self-authored messages early).
    bot_member_id: MemberId,
    /// Current cursor position in `events`.
    cursor_seq: EventSeq,
    /// Subscribed event types.
    events: Vec<String>,
}

/// One raw row read from `events` during cursor ingest.
#[derive(Debug, sqlx::FromRow)]
struct LogEventRow {
    /// Workspace event sequence number.
    seq: EventSeq,
    /// Event creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Audience kind.
    audience: String,
    /// Audience channel or member ID.
    audience_id: Option<Uuid>,
    /// Optional semantic disambiguation tag (`message.edited`, `channel.created`, etc.).
    app_event_kind: Option<String>,
    /// Raw JSON text of the stored [`Event`].
    payload: String,
}

/// Materializes up to [`INGEST_EVENTS_BATCH`] events for one subscription without locking the
/// workspace row. Returns `true` when the batch was full and more events likely remain.
async fn ingest_one_subscription(app: &App, app_id: BotAppId, workspace_id: WorkspaceId, now: Timestamp) -> Result<bool> {
    let mut tx = app.begin_db().await?;
    let sub: Option<LockedSub> = sqlx::query_as(
        "select a.bot_member_id, s.cursor_seq, s.events
           from app_event_subscriptions s
           join apps a on a.id = s.app_id
          where s.app_id = $1
            and s.workspace_id = $2
            and s.paused_at is null
            and a.disabled_at is null
          for update of s skip locked",
    )
    .bind(app_id)
    .bind(workspace_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(sub) = sub else {
        tx.rollback().await?;
        return Ok(false);
    };

    // Read the workspace's committed upper bound BEFORE scanning `events`. Because `Change` updates
    // `workspaces.event_seq` atomically with `events`, every row with `seq <= upper_bound` is
    // already committed (or trimmed), and any concurrent writer committing afterwards gets
    // `seq > upper_bound`. Advancing `cursor_seq` to `upper_bound` on an empty scan can therefore
    // never skip an event that committed between two reads.
    let upper_bound: EventSeq =
        sqlx::query_scalar("select event_seq from workspaces where id = $1").bind(workspace_id).fetch_one(&mut *tx).await?;
    if upper_bound <= sub.cursor_seq {
        tx.commit().await?;
        return Ok(false);
    }

    let subscribed: HashSet<AppEventType> = sub.events.iter().filter_map(|s| s.parse::<AppEventType>().ok()).collect();
    let rows: Vec<LogEventRow> = sqlx::query_as(
        "select seq, created_at, audience, audience_id, app_event_kind, payload::text as payload
           from events
          where workspace_id = $1 and seq > $2 and seq <= $3
          order by seq asc
          limit $4",
    )
    .bind(workspace_id)
    .bind(sub.cursor_seq)
    .bind(upper_bound)
    .bind(INGEST_EVENTS_BATCH)
    .fetch_all(&mut *tx)
    .await?;

    if rows.is_empty() {
        // Every event in `(sub.cursor_seq, upper_bound]` was already trimmed before our scan.
        sqlx::query("update app_event_subscriptions set cursor_seq = $2 where app_id = $1")
            .bind(app_id)
            .bind(upper_bound)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(false);
    }

    let full_batch = rows.len() >= usize::try_from(INGEST_EVENTS_BATCH).unwrap_or(usize::MAX);
    let last_seq = rows.last().map_or(sub.cursor_seq, |r| r.seq);
    let age_cutoff = sub_duration(now, app.app_events.options.max_delivery_age);

    // Pre-parse each event once and batch-load `channels.kind` for any `MessagePosted` channels in
    // this slice so we route DMs to `message.dm` and regular channels to `message.posted`.
    let parsed_rows: Vec<(LogEventRow, Event)> =
        rows.into_iter().filter_map(|row| serde_json::from_str::<Event>(&row.payload).ok().map(|event| (row, event))).collect();

    let mut dm_check_channels: Vec<ChannelId> = parsed_rows
        .iter()
        .filter_map(|(_, ev)| match ev {
            Event::MessagePosted { message, .. } if message.kind.is_user() => Some(message.channel),
            _ => None,
        })
        .collect();
    dm_check_channels.sort_unstable();
    dm_check_channels.dedup();
    let channel_kinds: HashMap<ChannelId, ChannelKind> = if dm_check_channels.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (ChannelId, ChannelKind)>("select id, kind from channels where workspace_id = $1 and id = any($2)")
            .bind(workspace_id)
            .bind(&dm_check_channels)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect()
    };

    let now_sql = jiff_sqlx::Timestamp::from(now);
    for (row, event) in parsed_rows {
        if row.created_at.to_jiff() <= age_cutoff {
            continue;
        }
        for (event_type, order_key) in classify_event(&row, &event, sub.bot_member_id, &channel_kinds) {
            if !subscribed.contains(&event_type) {
                continue;
            }
            sqlx::query(
                "insert into app_event_deliveries (
                     id, workspace_id, app_id, event_seq, event_type, order_key, event_created_at, next_attempt_at, created_at
                 )
                 values ($1, $2, $3, $4, $5, $6, $7, $8, $8)
                 on conflict (app_id, event_seq, event_type) do nothing",
            )
            .bind(AppEventId::new())
            .bind(workspace_id)
            .bind(app_id)
            .bind(row.seq)
            .bind(event_type.as_str())
            .bind(order_key)
            .bind(row.created_at)
            .bind(now_sql)
            .execute(&mut *tx)
            .await?;
        }
    }

    sqlx::query("update app_event_subscriptions set cursor_seq = $2 where app_id = $1")
        .bind(app_id)
        .bind(last_seq)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(full_batch)
}

/// Maps one stored workspace event into zero, one, or two candidate `(AppEventType, order_key)`
/// deliveries for a bot, applying loop prevention before queueing.
///
/// Final permission, scope, membership, and live-content checks still run before every HTTP try.
fn classify_event(
    row: &LogEventRow,
    event: &Event,
    bot_member: MemberId,
    channel_kinds: &HashMap<ChannelId, ChannelKind>,
) -> Vec<(AppEventType, Uuid)> {
    let mut out = Vec::new();
    match event {
        Event::MessagePosted { message, mentions, .. } => {
            if !message.kind.is_user() || message.author == bot_member {
                return out;
            }
            let Some(&kind) = channel_kinds.get(&message.channel) else {
                return out;
            };
            if kind.is_direct() {
                out.push((AppEventType::DirectMessage, message.channel.0));
            } else {
                out.push((AppEventType::MessagePosted, message.channel.0));
                if mentions.members.contains(&bot_member) {
                    out.push((AppEventType::AppMention, message.channel.0));
                }
            }
        }
        Event::MessageUpdated { message } => {
            if message.author == bot_member {
                return out;
            }
            match row.app_event_kind.as_deref() {
                Some("message.edited") => out.push((AppEventType::MessageEdited, message.channel.0)),
                Some("message.deleted") => out.push((AppEventType::MessageDeleted, message.channel.0)),
                _ => {}
            }
        }
        Event::ReactionUpdated { channel, member, on, .. } => {
            if *member == bot_member {
                return out;
            }
            let kind = if *on { AppEventType::ReactionAdded } else { AppEventType::ReactionRemoved };
            out.push((kind, channel.0));
        }
        Event::ChannelJoined { entry } => {
            if !entry.channel.kind.is_direct() && row.audience == "member" && row.audience_id.is_some() {
                out.push((AppEventType::MemberJoinedChannel, entry.channel.id.0));
            }
        }
        Event::ChannelLeft { channel } => {
            if row.audience == "member" && row.audience_id.is_some() {
                out.push((AppEventType::MemberLeftChannel, channel.0));
            }
        }
        Event::ChannelUpdated { channel } => {
            if channel.kind.is_direct() {
                return out;
            }
            match row.app_event_kind.as_deref() {
                Some("channel.created") => out.push((AppEventType::ChannelCreated, channel.id.0)),
                Some("channel.renamed") => out.push((AppEventType::ChannelRenamed, channel.id.0)),
                Some("channel.archived") => out.push((AppEventType::ChannelArchived, channel.id.0)),
                _ => {}
            }
        }
        Event::MemberUpdated { member } if row.app_event_kind.as_deref() == Some("member.joined_workspace") && member.id != bot_member => {
            out.push((AppEventType::MemberJoinedWorkspace, Uuid::nil()));
        }
        _ => {}
    }
    out
}

/// Measures the age of the oldest due active delivery for Prometheus `rivet_worker_oldest_due_age_seconds`.
async fn oldest_due_delivery_age(app: &App, now: Timestamp) -> sqlx::Result<Duration> {
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let oldest: Option<jiff_sqlx::Timestamp> = sqlx::query_scalar(
        "select min(least(d.next_attempt_at, coalesce(d.lease_until, d.next_attempt_at)))
           from app_event_deliveries d
           join app_event_subscriptions s on s.app_id = d.app_id
           join apps a on a.id = s.app_id
          where s.paused_at is null
            and a.disabled_at is null
            and d.next_attempt_at <= $1
            and (d.lease_until is null or d.lease_until <= $1)",
    )
    .bind(now_sql)
    .fetch_one(&app.db)
    .await?;
    Ok(due_age(now, oldest))
}

/// One claimed delivery row leased to this server.
#[derive(Debug, sqlx::FromRow)]
struct ClaimedDelivery {
    /// Stable delivery / event ID.
    id: AppEventId,
    /// Owning workspace ID.
    workspace_id: WorkspaceId,
    /// Subscribed app ID.
    app_id: BotAppId,
    /// Sequence number of the source event in `events`.
    event_seq: EventSeq,
    /// Wire event type string (such as `"message.posted"`).
    event_type: String,
    /// Timestamp when the underlying workspace event was logged.
    event_created_at: jiff_sqlx::Timestamp,
    /// Completed failed attempts before this claim.
    attempts: i32,
    /// Fencing token minted for this lease so stale responses cannot overwrite a newer claim.
    lease_token: Uuid,
}

/// Atomically claims up to `limit` head-of-line due deliveries across competing servers.
///
/// Enforces per-`(app_id, order_key)` FIFO ordering by claiming a row only when no earlier pending
/// row exists for the same `(app_id, order_key)`, and excludes full workspaces and apps so a slow
/// receiver never starves others.
async fn claim_deliveries(app: &App, now: Timestamp, limit: usize) -> Result<Vec<ClaimedDelivery>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let lease_until = add_duration(now, app.app_events.options.lease_ttl);
    let lease_token = Uuid::now_v7();
    let full_workspaces = app.app_events.limiter.full_workspaces();
    let full_apps = app.app_events.limiter.full_apps();

    let rows: Vec<ClaimedDelivery> = sqlx::query_as(
        "with candidates as (
             select d.id
               from app_event_deliveries d
               join app_event_subscriptions s on s.app_id = d.app_id
               join apps a on a.id = s.app_id
              where s.paused_at is null
                and a.disabled_at is null
                and d.next_attempt_at <= $1
                and (d.lease_until is null or d.lease_until <= $1)
                and d.workspace_id <> all($4)
                and d.app_id <> all($5)
                and not exists (
                    select 1
                      from app_event_deliveries earlier
                     where earlier.app_id = d.app_id
                       and earlier.order_key = d.order_key
                       and (earlier.event_seq, earlier.event_type) < (d.event_seq, d.event_type)
                )
              order by d.next_attempt_at asc, d.event_seq asc
              limit $3
              for update of d skip locked
         )
         update app_event_deliveries d
            set lease_until = $2,
                lease_token = $6
           from candidates c
          where d.id = c.id
         returning d.id, d.workspace_id, d.app_id, d.event_seq, d.event_type, d.event_created_at, d.attempts, d.lease_token",
    )
    .bind(jiff_sqlx::Timestamp::from(now))
    .bind(jiff_sqlx::Timestamp::from(lease_until))
    .bind(i64::try_from(limit).unwrap_or(i64::MAX))
    .bind(&full_workspaces)
    .bind(&full_apps)
    .bind(lease_token)
    .fetch_all(&app.db)
    .await?;
    Ok(rows)
}

/// Prepared signed HTTP delivery ready to send after live authorization and entity loading.
enum DeliveryPlan {
    /// Ready to send to `url` signed with `secrets` for subscription version `sub_version`.
    Send {
        /// Subscription `version` read at prepare time; checked on completion to fence stale URLs.
        sub_version: i64,
        /// Destination URL.
        url: String,
        /// Active signing secret(s).
        secrets: Vec<Secret>,
        /// Encoded JSON request body.
        body: Bytes,
    },
    /// Permanently ineligible (deleted message, left channel, revoked scope, unsubscribed): delete row.
    Drop,
    /// Temporarily inactive (app disabled or subscription paused concurrently): release lease only.
    Defer,
}

/// Processes one claimed delivery: verifies expiry, re-checks live permissions and builds the
/// public payload in a snapshot, sends the signed HTTPS request with no DB lock held, and records
/// the fenced outcome.
async fn process_delivery(app: &App, delivery: ClaimedDelivery) -> Result<()> {
    let now = app.now();
    let max_attempts = i32::try_from(app.app_events.options.max_attempts).unwrap_or(i32::MAX);
    let age_cutoff = sub_duration(now, app.app_events.options.max_delivery_age);
    if delivery.attempts >= max_attempts || delivery.event_created_at.to_jiff() <= age_cutoff {
        delete_fenced(app, delivery.id, delivery.lease_token).await?;
        return Ok(());
    }

    let Ok(event_type) = delivery.event_type.parse::<AppEventType>() else {
        delete_fenced(app, delivery.id, delivery.lease_token).await?;
        return Ok(());
    };

    let plan = prepare_delivery(app, &delivery, event_type, now).await?;
    let (sub_version, url, secrets, body) = match plan {
        DeliveryPlan::Send { sub_version, url, secrets, body } => (sub_version, url, secrets, body),
        DeliveryPlan::Drop => {
            delete_fenced(app, delivery.id, delivery.lease_token).await?;
            return Ok(());
        }
        DeliveryPlan::Defer => {
            release_lease(app, delivery.id, delivery.lease_token).await?;
            return Ok(());
        }
    };

    let send_at = app.now();
    let headers = build_signed_headers(&secrets, send_at.as_second(), &body, Some(delivery.id))?;
    let config = app.app_events.post_config(false);
    let started = Instant::now();
    let response = post_json(&url, body, &headers, &app.app_events.tls, &config).await;
    let duration_ms = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);

    finish_delivery(app, &delivery, sub_version, response, duration_ms).await
}

/// Live app, bot, and subscription metadata loaded inside one repeatable-read snapshot before
/// sending an event.
#[derive(Debug, sqlx::FromRow)]
struct LiveSubContext {
    /// Bot member ID owned by the app.
    bot_member_id: MemberId,
    /// Current app scopes.
    scopes: Vec<String>,
    /// Whether the app is currently enabled.
    app_enabled: bool,
    /// Whether the bot member is currently active.
    bot_active: bool,
    /// Current subscription URL.
    url: String,
    /// Subscription URL generation, bumped whenever `url` changes.
    version: i64,
    /// Currently subscribed event types.
    events: Vec<String>,
    /// Whether the subscription is currently paused.
    paused: bool,
}

/// Live message fields read from `messages` (`deleted_at is null`) at delivery time.
#[derive(Debug, sqlx::FromRow)]
struct LiveMessageRow {
    /// Message ID.
    id: MessageId,
    /// Owning channel ID.
    channel_id: ChannelId,
    /// Message author.
    author_id: MemberId,
    /// Current message text.
    text: String,
    /// Current message interactive blocks.
    blocks: Json<Vec<Block>>,
    /// Optional thread root ID.
    thread_id: Option<MessageId>,
    /// Whether a reply also showed in the channel.
    broadcast: bool,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last edit timestamp, if edited.
    edited_at: Option<jiff_sqlx::Timestamp>,
    /// Channel kind (`public`, `private`, `dm`, `group`).
    channel_kind: ChannelKind,
    /// Whether the app's bot is currently a member of `channel_id`.
    bot_in_channel: bool,
}

/// Live channel fields read from `channels` at delivery time.
#[derive(Debug, sqlx::FromRow)]
struct LiveChannelRow {
    /// Channel ID.
    id: ChannelId,
    /// Channel name.
    name: String,
    /// Channel kind.
    kind: ChannelKind,
    /// Channel topic.
    topic: String,
    /// Channel purpose.
    purpose: String,
    /// Whether archived.
    archived: bool,
    /// Channel creator, if known.
    created_by: Option<MemberId>,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Whether the app's bot is currently a member of this channel.
    bot_in_channel: bool,
}

/// Live member fields read from `members` at delivery time.
#[derive(Debug, sqlx::FromRow)]
struct LiveMemberRow {
    /// Member ID.
    id: MemberId,
    /// Display name.
    display_name: String,
    /// Full name.
    full_name: String,
    /// Workspace role.
    role: Role,
    /// Whether the member is a bot.
    is_bot: bool,
    /// Workspace join timestamp.
    joined_at: jiff_sqlx::Timestamp,
}

/// Re-checks the live app, scopes, bot status, channel membership, and live entity state inside
/// one repeatable-read snapshot and builds the public versioned JSON payload if still permitted.
async fn prepare_delivery(app: &App, delivery: &ClaimedDelivery, event_type: AppEventType, now: Timestamp) -> Result<DeliveryPlan> {
    let mut tx = app.snapshot().await?;
    let ctx: Option<LiveSubContext> = sqlx::query_as(
        "select a.bot_member_id,
                a.scopes,
                a.disabled_at is null as app_enabled,
                m.deactivated_at is null as bot_active,
                s.url,
                s.version,
                s.events,
                s.paused_at is not null as paused
           from app_event_subscriptions s
           join apps a on a.id = s.app_id
           join members m on m.id = a.bot_member_id
          where s.app_id = $1 and s.workspace_id = $2",
    )
    .bind(delivery.app_id)
    .bind(delivery.workspace_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(ctx) = ctx else {
        tx.commit().await?;
        return Ok(DeliveryPlan::Drop);
    };
    if !ctx.app_enabled || !ctx.bot_active || ctx.paused {
        tx.commit().await?;
        return Ok(DeliveryPlan::Defer);
    }

    let live_scopes = BotScopes::from_strings(&ctx.scopes);
    if !live_scopes.contains(event_type.required_scope()) || !ctx.events.iter().any(|e| e == event_type.as_str()) {
        tx.commit().await?;
        return Ok(DeliveryPlan::Drop);
    }

    let Some(secrets) = load_active_secrets(app, &mut tx, delivery.app_id, now).await? else {
        tx.commit().await?;
        return Ok(DeliveryPlan::Drop);
    };

    let event_row: Option<(String, Option<Uuid>, String)> =
        sqlx::query_as("select audience, audience_id, payload::text as payload from events where workspace_id = $1 and seq = $2")
            .bind(delivery.workspace_id)
            .bind(delivery.event_seq)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((audience, audience_id, raw_payload)) = event_row else {
        tx.commit().await?;
        return Ok(DeliveryPlan::Drop);
    };
    let Ok(stored_event) = serde_json::from_str::<Event>(&raw_payload) else {
        tx.commit().await?;
        return Ok(DeliveryPlan::Drop);
    };
    if matches!(stored_event, Event::Redacted) {
        tx.commit().await?;
        return Ok(DeliveryPlan::Drop);
    }

    let payload =
        build_live_payload(&mut tx, delivery.workspace_id, ctx.bot_member_id, event_type, &stored_event, &audience, audience_id, now)
            .await?;
    tx.commit().await?;

    let Some(payload) = payload else {
        return Ok(DeliveryPlan::Drop);
    };

    let envelope = AppEventRequest::Event {
        schema_version: APP_EVENT_SCHEMA_VERSION,
        event_id: delivery.id,
        workspace_id: delivery.workspace_id,
        app_id: delivery.app_id,
        occurred_at: delivery.event_created_at.to_jiff(),
        event: payload,
    };
    let body = Bytes::from(serde_json::to_vec(&envelope).map_err(|_| anyhow::anyhow!("couldn't encode app event JSON"))?);
    Ok(DeliveryPlan::Send { sub_version: ctx.version, url: ctx.url, secrets, body })
}

/// Checks live database tables (never `preserved_messages`) and constructs the public
/// [`AppEventPayload`] for `event_type`, returning `None` if the bot may no longer read it or the
/// underlying content was deleted or purged.
#[expect(clippy::too_many_arguments, reason = "keeps live payload projection explicit inside one read snapshot")]
async fn build_live_payload(
    db: &mut PgConnection,
    workspace_id: WorkspaceId,
    bot_member: MemberId,
    event_type: AppEventType,
    stored: &Event,
    audience: &str,
    audience_id: Option<Uuid>,
    now: Timestamp,
) -> Result<Option<AppEventPayload>> {
    match (event_type, stored) {
        (
            AppEventType::MessagePosted | AppEventType::AppMention | AppEventType::DirectMessage,
            Event::MessagePosted { message, mentions, .. },
        ) => {
            if !message.kind.is_user() || message.author == bot_member {
                return Ok(None);
            }
            let Some(live) = fetch_live_message(db, workspace_id, message.id, bot_member).await? else {
                return Ok(None);
            };
            if live.author_id == bot_member || !live.bot_in_channel {
                return Ok(None);
            }
            let is_direct = live.channel_kind.is_direct();
            let public_msg = into_event_message(live);
            match event_type {
                AppEventType::MessagePosted if !is_direct => Ok(Some(AppEventPayload::MessagePosted {
                    message: public_msg,
                    mentions: mentions.members.clone(),
                    mentions_everyone: mentions.everyone,
                })),
                AppEventType::AppMention if !is_direct && mentions.members.contains(&bot_member) => {
                    Ok(Some(AppEventPayload::AppMention { message: public_msg }))
                }
                AppEventType::DirectMessage if is_direct => Ok(Some(AppEventPayload::DirectMessage { message: public_msg })),
                _ => Ok(None),
            }
        }
        (AppEventType::MessageEdited, Event::MessageUpdated { message }) => {
            if message.author == bot_member {
                return Ok(None);
            }
            let Some(live) = fetch_live_message(db, workspace_id, message.id, bot_member).await? else {
                return Ok(None);
            };
            if live.author_id == bot_member || !live.bot_in_channel {
                return Ok(None);
            }
            Ok(Some(AppEventPayload::MessageEdited { message: into_event_message(live) }))
        }
        (AppEventType::MessageDeleted, Event::MessageUpdated { message }) => {
            if message.author == bot_member {
                return Ok(None);
            }
            // Confirm the channel still exists and the bot is currently in it. Never read or emit
            // any message text; read `deleted_at` from the soft-deleted row if still present.
            if !bot_is_in_channel(db, workspace_id, message.channel, bot_member).await? {
                return Ok(None);
            }
            let deleted_at: Option<jiff_sqlx::Timestamp> =
                sqlx::query_scalar("select deleted_at from messages where id = $1 and workspace_id = $2")
                    .bind(message.id)
                    .bind(workspace_id)
                    .fetch_optional(&mut *db)
                    .await?
                    .flatten();
            let deleted_at = deleted_at.map_or(now, |t| t.to_jiff());
            Ok(Some(AppEventPayload::MessageDeleted {
                channel_id: message.channel,
                message_id: message.id,
                thread_id: message.thread,
                deleted_at,
            }))
        }
        (AppEventType::ReactionAdded | AppEventType::ReactionRemoved, Event::ReactionUpdated { channel, message, emoji, member, on }) => {
            if *member == bot_member {
                return Ok(None);
            }
            let expected_on = event_type == AppEventType::ReactionAdded;
            if *on != expected_on {
                return Ok(None);
            }
            // Verify the target message is still live (not deleted/purged) and the bot is in the channel.
            let Some(live) = fetch_live_message(db, workspace_id, *message, bot_member).await? else {
                return Ok(None);
            };
            if live.channel_id != *channel || !live.bot_in_channel {
                return Ok(None);
            }
            let payload = if expected_on {
                AppEventPayload::ReactionAdded { channel_id: *channel, message_id: *message, member_id: *member, emoji: emoji.clone() }
            } else {
                AppEventPayload::ReactionRemoved { channel_id: *channel, message_id: *message, member_id: *member, emoji: emoji.clone() }
            };
            Ok(Some(payload))
        }
        (AppEventType::MemberJoinedChannel, Event::ChannelJoined { entry }) => {
            if audience != "member" {
                return Ok(None);
            }
            let Some(member_uuid) = audience_id else {
                return Ok(None);
            };
            let Some(live_channel) = fetch_live_channel(db, workspace_id, entry.channel.id, bot_member).await? else {
                return Ok(None);
            };
            if live_channel.kind.is_direct() || !live_channel.bot_in_channel {
                return Ok(None);
            }
            Ok(Some(AppEventPayload::MemberJoinedChannel { channel_id: live_channel.id, member_id: MemberId(member_uuid) }))
        }
        (AppEventType::MemberLeftChannel, Event::ChannelLeft { channel }) => {
            if audience != "member" {
                return Ok(None);
            }
            let Some(member_uuid) = audience_id else {
                return Ok(None);
            };
            let Some(live_channel) = fetch_live_channel(db, workspace_id, *channel, bot_member).await? else {
                return Ok(None);
            };
            if live_channel.kind.is_direct() || !live_channel.bot_in_channel {
                return Ok(None);
            }
            Ok(Some(AppEventPayload::MemberLeftChannel { channel_id: live_channel.id, member_id: MemberId(member_uuid) }))
        }
        (
            AppEventType::ChannelCreated | AppEventType::ChannelRenamed | AppEventType::ChannelArchived,
            Event::ChannelUpdated { channel },
        ) => {
            let Some(live) = fetch_live_channel(db, workspace_id, channel.id, bot_member).await? else {
                return Ok(None);
            };
            if live.kind.is_direct() {
                return Ok(None);
            }
            // Private channels are visible only if the bot is currently a member of that channel.
            if live.kind == ChannelKind::Private && !live.bot_in_channel {
                return Ok(None);
            }
            let public_channel = AppEventChannel {
                id: live.id,
                name: live.name,
                kind: live.kind,
                topic: live.topic,
                purpose: live.purpose,
                archived: live.archived,
                created_by: live.created_by,
                created_at: live.created_at.to_jiff(),
            };
            let payload = match event_type {
                AppEventType::ChannelCreated => AppEventPayload::ChannelCreated { channel: public_channel },
                AppEventType::ChannelRenamed => AppEventPayload::ChannelRenamed { channel: public_channel },
                AppEventType::ChannelArchived => AppEventPayload::ChannelArchived { channel: public_channel },
                _ => return Ok(None),
            };
            Ok(Some(payload))
        }
        (AppEventType::MemberJoinedWorkspace, Event::MemberUpdated { member }) => {
            if member.id == bot_member {
                return Ok(None);
            }
            let live: Option<LiveMemberRow> = sqlx::query_as(
                "select id, display_name, full_name, role, is_bot, joined_at
                   from members
                  where id = $1
                    and workspace_id = $2
                    and deactivated_at is null
                    and (role <> 'guest' or guest_expires_at is null or guest_expires_at > $3)",
            )
            .bind(member.id)
            .bind(workspace_id)
            .bind(jiff_sqlx::Timestamp::from(now))
            .fetch_optional(db)
            .await?;
            let Some(live) = live else {
                return Ok(None);
            };
            Ok(Some(AppEventPayload::MemberJoinedWorkspace {
                member: AppEventMember {
                    id: live.id,
                    display_name: live.display_name,
                    full_name: live.full_name,
                    role: live.role,
                    bot: live.is_bot,
                    joined_at: live.joined_at.to_jiff(),
                },
            }))
        }
        _ => Ok(None),
    }
}

/// Fetches a live (non-deleted) message paired with its channel kind and whether `bot_member` is
/// currently a member of that channel.
async fn fetch_live_message(
    db: &mut PgConnection,
    workspace_id: WorkspaceId,
    message_id: MessageId,
    bot_member: MemberId,
) -> Result<Option<LiveMessageRow>> {
    let row = sqlx::query_as(
        "select m.id, m.channel_id, m.author_id, m.text, m.blocks, m.thread_id, m.broadcast, m.created_at, m.edited_at,
                c.kind as channel_kind,
                exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $3) as bot_in_channel
           from messages m
           join channels c on c.id = m.channel_id and c.workspace_id = m.workspace_id
          where m.id = $1
            and m.workspace_id = $2
            and m.deleted_at is null
            and m.kind in ('text', 'action')",
    )
    .bind(message_id)
    .bind(workspace_id)
    .bind(bot_member)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

/// Converts a [`LiveMessageRow`] into the public [`AppEventMessage`].
fn into_event_message(live: LiveMessageRow) -> AppEventMessage {
    AppEventMessage {
        id: live.id,
        channel_id: live.channel_id,
        author_id: live.author_id,
        text: live.text,
        blocks: live.blocks.0,
        thread_id: live.thread_id,
        broadcast: live.broadcast,
        created_at: live.created_at.to_jiff(),
        edited_at: live.edited_at.map(|t| t.to_jiff()),
    }
}

/// Fetches a live channel paired with whether `bot_member` is currently a member of it.
async fn fetch_live_channel(
    db: &mut PgConnection,
    workspace_id: WorkspaceId,
    channel_id: ChannelId,
    bot_member: MemberId,
) -> Result<Option<LiveChannelRow>> {
    let row = sqlx::query_as(
        "select c.id, c.name, c.kind, c.topic, c.purpose, c.archived_at is not null as archived, c.created_by, c.created_at,
                exists(select from channel_members cm where cm.channel_id = c.id and cm.member_id = $3) as bot_in_channel
           from channels c
          where c.id = $1 and c.workspace_id = $2",
    )
    .bind(channel_id)
    .bind(workspace_id)
    .bind(bot_member)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

/// Checks whether `channel_id` still exists in `workspace_id` and `bot_member` is in it.
async fn bot_is_in_channel(db: &mut PgConnection, workspace_id: WorkspaceId, channel_id: ChannelId, bot_member: MemberId) -> Result<bool> {
    let in_channel: bool = sqlx::query_scalar(
        "select exists(
             select 1
               from channels c
               join channel_members cm on cm.channel_id = c.id
              where c.id = $1 and c.workspace_id = $2 and cm.member_id = $3
         )",
    )
    .bind(channel_id)
    .bind(workspace_id)
    .bind(bot_member)
    .fetch_one(db)
    .await?;
    Ok(in_channel)
}

// -------------------------------------------------------------------------------------------------
// Recording delivery outcomes, retries, 410 removal, auto-pause, and manager notifications
// -------------------------------------------------------------------------------------------------

/// Records the outcome of one delivery attempt, fenced by both `sub_version` (so a late response
/// from a previous URL can never affect a reconfigured subscription) and `delivery.lease_token`
/// (so a slow server can never overwrite another server's takeover).
///
/// Locks `app_event_subscriptions` before `app_event_deliveries` and `app_event_secrets`, matching
/// the global lock order in [`crate::sso::domain_lock_key`] so `finish_delivery` can never
/// deadlock with `apps.removeEvents` or `apps.setEvents`.
async fn finish_delivery(
    app: &App,
    delivery: &ClaimedDelivery,
    sub_version: i64,
    response: std::result::Result<crate::links::fetch::PostResponse, FetchFailure>,
    duration_ms: u32,
) -> Result<()> {
    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let attempt_num = u32::try_from(delivery.attempts).unwrap_or(0).saturating_add(1);

    let (succeeded, status_code, retry_after, error_label, is_gone) = match response {
        Ok(resp) if resp.status.is_success() => (true, Some(resp.status.as_u16()), None, None, false),
        Ok(resp) if resp.status == http::StatusCode::GONE => (false, Some(410), None, Some("http_410_gone"), true),
        Ok(resp) => (false, Some(resp.status.as_u16()), resp.retry_after, Some("http_status"), false),
        Err(reason) => (false, None, None, Some(reason.as_str()), false),
    };

    let mut tx = app.begin_db().await?;
    // Lock `app_event_subscriptions` FIRST (before `app_event_deliveries`) to follow the global
    // lock order and confirm the subscription's URL version still matches what we sent to.
    let current_version: Option<i64> =
        sqlx::query_scalar("select version from app_event_subscriptions where app_id = $1 and workspace_id = $2 for update")
            .bind(delivery.app_id)
            .bind(delivery.workspace_id)
            .fetch_optional(&mut *tx)
            .await?;
    if current_version != Some(sub_version) {
        tx.rollback().await?;
        return Ok(());
    }

    // Confirm this server still owns the delivery lease before recording or mutating state.
    let still_owner: bool =
        sqlx::query_scalar("select exists(select from app_event_deliveries where id = $1 and lease_token = $2 for update)")
            .bind(delivery.id)
            .bind(delivery.lease_token)
            .fetch_one(&mut *tx)
            .await?;
    if !still_owner {
        tx.rollback().await?;
        return Ok(());
    }

    record_history(
        &mut tx,
        delivery.workspace_id,
        delivery.app_id,
        delivery.id,
        &delivery.event_type,
        attempt_num,
        succeeded,
        status_code,
        error_label,
        duration_ms,
        now,
    )
    .await?;

    if succeeded {
        sqlx::query("delete from app_event_deliveries where id = $1 and lease_token = $2")
            .bind(delivery.id)
            .bind(delivery.lease_token)
            .execute(&mut *tx)
            .await?;
        sqlx::query("update app_event_subscriptions set consecutive_failures = 0 where app_id = $1 and version = $2")
            .bind(delivery.app_id)
            .bind(sub_version)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(());
    }

    if is_gone {
        sqlx::query("delete from app_event_subscriptions where app_id = $1 and version = $2")
            .bind(delivery.app_id)
            .bind(sub_version)
            .execute(&mut *tx)
            .await?;
        sqlx::query("delete from app_event_secrets where app_id = $1").bind(delivery.app_id).execute(&mut *tx).await?;
        tx.commit().await?;
        let reason = "The receiver answered HTTP 410 Gone.";
        audit_and_notify_managers(app, delivery.workspace_id, delivery.app_id, ManagerAlert::Ended, reason, now).await;
        return Ok(());
    }

    // Transient or persistent failure: increment consecutive failure count and check auto-pause.
    let failures: Option<i32> = sqlx::query_scalar(
        "update app_event_subscriptions
            set consecutive_failures = consecutive_failures + 1
          where app_id = $1 and version = $2
         returning consecutive_failures",
    )
    .bind(delivery.app_id)
    .bind(sub_version)
    .fetch_optional(&mut *tx)
    .await?;
    let failures = failures.and_then(|n| u32::try_from(n).ok()).unwrap_or(0);

    let next_attempts = delivery.attempts.saturating_add(1);
    let max_attempts = i32::try_from(app.app_events.options.max_attempts).unwrap_or(i32::MAX);
    let max_age_deadline = add_duration(delivery.event_created_at.to_jiff(), app.app_events.options.max_delivery_age);
    let delay = next_retry_delay(&app.app_events.options, attempt_num, retry_after.as_deref(), now);
    let next_at = add_duration(now, delay);

    let pause_reason = if failures >= app.app_events.options.pause_after_failures {
        let summary = failure_summary(status_code, error_label);
        let reason = format!("Paused after {failures} consecutive delivery failures ({summary}).");
        let paused = sqlx::query(
            "update app_event_subscriptions
                set paused_at = $2,
                    pause_reason = $3,
                    paused_by = null,
                    updated_at = $2
              where app_id = $1 and version = $4 and paused_at is null",
        )
        .bind(delivery.app_id)
        .bind(now_sql)
        .bind(&reason)
        .bind(sub_version)
        .execute(&mut *tx)
        .await?;
        (paused.rows_affected() > 0).then_some(reason)
    } else {
        None
    };

    if next_attempts >= max_attempts || next_at > max_age_deadline {
        sqlx::query("delete from app_event_deliveries where id = $1 and lease_token = $2")
            .bind(delivery.id)
            .bind(delivery.lease_token)
            .execute(&mut *tx)
            .await?;
    } else {
        sqlx::query(
            "update app_event_deliveries
                set attempts = $3,
                    next_attempt_at = $4,
                    lease_until = null,
                    lease_token = null
              where id = $1 and lease_token = $2",
        )
        .bind(delivery.id)
        .bind(delivery.lease_token)
        .bind(next_attempts)
        .bind(jiff_sqlx::Timestamp::from(next_at))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;

    if let Some(reason) = pause_reason {
        audit_and_notify_managers(app, delivery.workspace_id, delivery.app_id, ManagerAlert::Paused, &reason, now).await;
    }
    Ok(())
}

/// Short safe summary of one failed delivery attempt, never containing URLs or bodies.
fn failure_summary(status_code: Option<u16>, error_label: Option<&str>) -> String {
    if let Some(code) = status_code {
        return format!("HTTP {code}");
    }
    match error_label {
        Some("timed_out") => "request timed out".into(),
        Some("disallowed_address") => "disallowed address".into(),
        Some("dns_failed") => "DNS lookup failed".into(),
        Some("redirect_failed") => "redirect refused".into(),
        Some("headers_too_large" | "body_too_large") => "response too large".into(),
        _ => "connection error".into(),
    }
}

/// Kind of lifecycle alert sent to an app's managers.
enum ManagerAlert {
    /// Subscription was automatically paused after repeated failures.
    Paused,
    /// Subscription was ended after HTTP 410 Gone.
    Ended,
}

/// Writes an audit log entry and emails every active human manager of `app_id` without ever
/// including the receiver URL, secret, or payload.
async fn audit_and_notify_managers(
    app: &App,
    workspace_id: WorkspaceId,
    app_id: BotAppId,
    alert: ManagerAlert,
    reason: &str,
    now: Timestamp,
) {
    let info: Option<(String, String, MemberId, MemberId)> = sqlx::query_as(
        "select w.name, a.name, a.bot_member_id, a.created_by
           from apps a
           join workspaces w on w.id = a.workspace_id
          where a.id = $1 and a.workspace_id = $2",
    )
    .bind(app_id)
    .bind(workspace_id)
    .fetch_optional(&app.db)
    .await
    .ok()
    .flatten();
    let Some((workspace_name, app_name, bot_member_id, created_by)) = info else {
        return;
    };

    if let Ok(mut change) = Change::begin_background(app, workspace_id).await {
        let action = match alert {
            ManagerAlert::Paused => "app.events_auto_paused",
            ManagerAlert::Ended => "app.events_ended",
        };
        let _ =
            record_audit(&mut change, workspace_id, bot_member_id, action, "app", Some(app_id.0), json!({ "reason": reason }), now).await;
        let _ = change.commit().await;
    }

    // Notify every active human member who is allowed to manage this app under the workspace policy.
    let manager_emails: Vec<String> = sqlx::query_scalar(
        "select distinct a.email::text
           from members m
           join accounts a on a.id = m.account_id
           join workspaces w on w.id = m.workspace_id
          where m.workspace_id = $1
            and not m.is_bot
            and m.deactivated_at is null
            and m.role <> 'guest'
            and (
                (w.who_can_manage_apps = 'owners' and m.role = 'owner')
                or (w.who_can_manage_apps = 'admins' and m.role in ('admin', 'owner'))
                or (w.who_can_manage_apps = 'members' and (m.role in ('admin', 'owner') or m.id = $2))
            )",
    )
    .bind(workspace_id)
    .bind(created_by)
    .fetch_all(&app.db)
    .await
    .unwrap_or_default();

    for email in manager_emails {
        let outgoing = match alert {
            ManagerAlert::Paused => mail::app_events_paused(&email, &workspace_name, &app_name, reason),
            ManagerAlert::Ended => mail::app_events_ended(&email, &workspace_name, &app_name, reason),
        };
        app.mailer.send_later(outgoing);
    }
}

/// Inserts one delivery history entry and prunes entries beyond [`MAX_HISTORY_PER_APP`] for `app_id`.
#[expect(clippy::too_many_arguments, reason = "maps directly to the columns of app_event_delivery_history")]
async fn record_history(
    db: &mut PgConnection,
    workspace_id: WorkspaceId,
    app_id: BotAppId,
    event_id: AppEventId,
    event_type: &str,
    attempt: u32,
    succeeded: bool,
    status_code: Option<u16>,
    error: Option<&str>,
    duration_ms: u32,
    attempted_at: Timestamp,
) -> Result<()> {
    sqlx::query(
        "insert into app_event_delivery_history (
             id, workspace_id, app_id, event_id, event_type, attempt, succeeded, status_code, error, duration_ms, attempted_at
         )
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(Uuid::now_v7())
    .bind(workspace_id)
    .bind(app_id)
    .bind(event_id)
    .bind(event_type)
    .bind(i32::try_from(attempt).unwrap_or(i32::MAX))
    .bind(succeeded)
    .bind(status_code.and_then(|c| i16::try_from(c).ok()))
    .bind(error)
    .bind(i32::try_from(duration_ms).unwrap_or(i32::MAX))
    .bind(jiff_sqlx::Timestamp::from(attempted_at))
    .execute(&mut *db)
    .await?;

    sqlx::query(
        "delete from app_event_delivery_history
          where app_id = $1
            and id not in (
                select id from app_event_delivery_history
                 where app_id = $1
                 order by id desc
                 limit $2
            )",
    )
    .bind(app_id)
    .bind(MAX_HISTORY_PER_APP)
    .execute(db)
    .await?;
    Ok(())
}

/// Deletes a delivery row only when this server still holds `lease_token`.
async fn delete_fenced(app: &App, id: AppEventId, lease_token: Uuid) -> Result<()> {
    sqlx::query("delete from app_event_deliveries where id = $1 and lease_token = $2").bind(id).bind(lease_token).execute(&app.db).await?;
    Ok(())
}

/// Releases a lease without incrementing `attempts`, fenced by `lease_token`.
async fn release_lease(app: &App, id: AppEventId, lease_token: Uuid) -> Result<()> {
    sqlx::query("update app_event_deliveries set lease_until = null, lease_token = null where id = $1 and lease_token = $2")
        .bind(id)
        .bind(lease_token)
        .execute(&app.db)
        .await?;
    Ok(())
}

/// Clears expired previous signing secrets once their rotation overlap window has ended.
async fn sweep_expired_previous_secrets(app: &App, now: Timestamp) -> sqlx::Result<()> {
    sqlx::query(
        "update app_event_secrets
            set previous_secret = null,
                previous_secret_encrypted = false,
                previous_expires_at = null
          where previous_expires_at is not null
            and previous_expires_at <= $1",
    )
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(&app.db)
    .await?;
    Ok(())
}

/// Adds a positive [`Duration`] to `ts`, saturating cleanly if out of range.
fn add_duration(ts: Timestamp, duration: Duration) -> Timestamp {
    SignedDuration::try_from(duration).ok().and_then(|d| ts.checked_add(d).ok()).unwrap_or(ts)
}

/// Subtracts a positive [`Duration`] from `ts`, saturating cleanly if out of range.
fn sub_duration(ts: Timestamp, duration: Duration) -> Timestamp {
    SignedDuration::try_from(duration).ok().and_then(|d| ts.checked_sub(d).ok()).unwrap_or(ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Confirms HMAC-SHA256 signing is deterministic, hex-encoded, and matches a constant-time check.
    #[test]
    fn signing_format_and_rotation_header_verify_in_constant_time() {
        let old_secret = Secret::new("rves_old_secret_value");
        let new_secret = Secret::new("rves_new_secret_value");
        let ts = 1_766_185_472i64;
        let body = br#"{"schema_version":1,"type":"test"}"#;

        let sig_new = sign_body(&new_secret, ts, body);
        let sig_old = sign_body(&old_secret, ts, body);
        assert!(sig_new.starts_with("v1="));
        assert_eq!(sig_new.len(), 3 + 64);
        assert_ne!(sig_new, sig_old);

        let headers = build_signed_headers(&[new_secret, old_secret], ts, body, None).unwrap();
        let header_val = headers.iter().find(|(n, _)| n == APP_EVENT_SIGNATURE_HEADER).unwrap().1.to_str().unwrap();
        let parts: Vec<&str> = header_val.split(',').collect();
        assert_eq!(parts, vec![sig_new.as_str(), sig_old.as_str()]);
    }

    /// Confirms `Retry-After` parses both delay-seconds and HTTP-date values, and caps at `max_retry_after`.
    #[test]
    fn retry_after_parses_seconds_and_http_date_and_respects_cap() {
        // Sat, 19 Dec 2026 23:04:32 GMT.
        let now = Timestamp::from_second(1_797_721_472).unwrap();
        assert_eq!(parse_retry_after("45", now), Some(Duration::from_secs(45)));
        assert_eq!(parse_retry_after(" 0 ", now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("Sat, 19 Dec 2026 23:05:32 GMT", now), Some(Duration::from_secs(60)));
        assert_eq!(parse_retry_after("Sat, 19 Dec 2026 23:03:32 GMT", now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("not-a-date", now), None);

        let options = AppEventsOptions {
            retry_base_delay: Duration::from_secs(2),
            retry_max_delay: Duration::from_secs(60),
            max_retry_after: Duration::from_secs(120),
            ..AppEventsOptions::default()
        };
        assert_eq!(next_retry_delay(&options, 1, Some("30"), now), Duration::from_secs(30));
        assert_eq!(next_retry_delay(&options, 1, Some("9999"), now), Duration::from_secs(120));

        // The cap limits the header only: backoff longer than the cap keeps its full wait.
        let slow = AppEventsOptions { retry_base_delay: Duration::from_secs(1500), retry_max_delay: Duration::from_secs(1500), ..options };
        assert!(next_retry_delay(&slow, 1, None, now) >= Duration::from_secs(750));
        assert!(next_retry_delay(&slow, 1, Some("30"), now) >= Duration::from_secs(750));
    }

    /// Confirms per-app, per-workspace, and global delivery limits isolate slow apps and workspaces.
    #[test]
    fn delivery_limiter_enforces_app_workspace_and_global_caps() {
        let limiter = DeliveryLimiter::new(4, 3, 2);
        let (ws1, ws2) = (WorkspaceId::new(), WorkspaceId::new());
        let (app1, app2, app3) = (BotAppId::new(), BotAppId::new(), BotAppId::new());

        let p1 = limiter.try_acquire(ws1, app1).expect("slot 1 for app1");
        let _p2 = limiter.try_acquire(ws1, app1).expect("slot 2 for app1");
        assert!(limiter.try_acquire(ws1, app1).is_none());
        assert_eq!(limiter.full_apps(), vec![app1]);
        assert!(limiter.full_workspaces().is_empty());

        let _p3 = limiter.try_acquire(ws1, app2).expect("other app in same workspace still runs");
        assert_eq!(limiter.full_workspaces(), vec![ws1]);
        assert!(limiter.try_acquire(ws1, app2).is_none());

        let _p4 = limiter.try_acquire(ws2, app3).expect("other workspace still runs");
        assert_eq!(limiter.free(), 0);
        assert!(limiter.try_acquire(ws2, app3).is_none());

        drop(p1);
        assert!(limiter.full_apps().is_empty());
        assert!(limiter.full_workspaces().is_empty());
        assert_eq!(limiter.free(), 1);
    }
}
