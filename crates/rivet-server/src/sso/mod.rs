//! OpenID Connect single sign-on for organisations and native desktop clients.
//!
//! # Architecture
//!
//! - Organisation admins (`org_members.role in ('admin', 'owner')`) configure one OIDC provider
//!   per organisation via `sso.getProvider`, `sso.setProvider`, and `sso.deleteProvider`.
//! - Domain ownership is confirmed by the server operator in `RIVET_SSO_VERIFIED_DOMAINS`
//!   (`<org_slug_or_id>:<domain>`). Requiring operator confirmation prevents an admin of one
//!   organisation from claiming another company's domain on a shared server.
//! - The desktop app starts a flow with `auth.sso.start` (sending its PKCE `S256` challenge and an
//!   RFC 8252 loopback redirect URI), opens the returned provider URL in the system browser, and
//!   receives a single-use exchange code when the server finishes `/auth/sso/callback` and
//!   redirects to loopback. `auth.sso.finish` trades that code and the PKCE verifier for a session.

/// Safe outbound HTTP/1.1 + rustls client for OIDC discovery, JWKS, and token requests.
mod fetch;
/// Asymmetric JWT signature and OIDC ID token claim verification using `aws-lc-rs`.
mod jwt;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context as _, bail};
use axum::Router;
use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, LOCATION, PRAGMA, REFERRER_POLICY};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use jiff::{SignedDuration, Timestamp};
use rivet_core::account::{Secret, Session};
use rivet_core::admin::normalize_domain;
use rivet_core::member::Update;
use rivet_core::sso::{
    CALLBACK_PATH, DeleteProvider, Finish, GetProvider, GetProviderOutput, MAX_CLIENT_ID_LEN, MAX_ISSUER_URL_LEN, MAX_SSO_DOMAINS,
    SetProvider, SsoProvider, Start, StartOutput, validate_loopback_redirect_uri, validate_pkce_challenge, validate_pkce_verifier,
};
use rivet_core::workspace::Role;
use rivet_core::{AccountId, ApiError, Empty, ErrorCode, MemberId, OrgId, SessionId, SsoProviderId, WorkspaceId};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use sqlx::{PgConnection, Postgres, Transaction};
use subtle::ConstantTimeEq as _;
use tokio_rustls::TlsConnector;
use tracing::Instrument as _;
use url::{Host, Url, form_urlencoded};
use uuid::Uuid;

use crate::accounts::{fetch_account, insert_sso_session, tidy_email};
use crate::admin::record_audit;
use crate::auth::{SignedIn, new_token, token_hash};
use crate::bus::Notice;
use crate::change::Change;
use crate::config::Config;
use crate::error::is_duplicate;
use crate::limits::{self, Bucket};
use crate::links::build_tls_connector;
use crate::metrics::Worker;
use crate::rpc::{Anyone, Rpc};
use crate::sso::fetch::{OidcFetchConfig, OidcFetchError, get_json, post_form_json, validate_provider_url};
use crate::sso::jwt::{JwkSet, JwtError, VerifiedIdToken, VerifyExpectations, verify_id_token};
use crate::{App, Result, scim, workspaces};

/// Maximum cached discovery or JWKS documents held in process memory.
const MAX_CACHE_ENTRIES: usize = 256;

/// Maximum length of an authorization `code` or `state` query parameter accepted on callback.
const MAX_CALLBACK_PARAM_LEN: usize = 4096;

/// AAD purpose tag binding encrypted OIDC client secrets in [`SecretKey::encrypt_sso`](crate::totp::SecretKey::encrypt_sso).
const AAD_CLIENT_SECRET: &[u8] = b"client_secret";

/// AAD purpose tag binding encrypted server-to-provider PKCE verifiers.
const AAD_PKCE_VERIFIER: &[u8] = b"pkce_verifier";

/// How often the background sweep removes expired `sso_flows` and `sso_exchange_codes` rows.
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Maximum expired rows deleted per SQL statement during one sweep pass.
const SWEEP_BATCH: i64 = 500;

/// Maximum batches per table during one sweep pass so huge backlogs never starve Postgres.
const MAX_SWEEP_BATCHES: usize = 20;

/// Tuning, operator policy, and test hooks for OpenID Connect single sign-on.
#[derive(Clone, Debug)]
pub struct SsoOptions {
    /// Public base URL of this server (no trailing slash), such as `https://chat.acme.com`.
    pub public_url: Option<String>,
    /// Operator-confirmed `(org_slug_or_id, domain)` ownership pairs.
    pub verified_domains: Vec<(String, String)>,
    /// Allows outbound OIDC requests to RFC 1918, IPv6 ULA, and loopback addresses (self-hosted IdPs).
    pub allow_private_ips: bool,
    /// Explicit loopback `(ip, port)` targets permitted over HTTP for tests only. Always empty in production.
    pub allowed_loopback_targets: Vec<SocketAddr>,
    /// Time limit for one DNS lookup, TCP connect, or TLS handshake to an OIDC provider.
    pub connect_timeout: Duration,
    /// Total time limit for one outbound OIDC request.
    pub total_timeout: Duration,
    /// Maximum total bytes of HTTP response headers accepted from a provider.
    pub max_header_bytes: usize,
    /// Maximum response body size accepted from discovery, JWKS, or token endpoints.
    pub max_body_bytes: usize,
    /// How long an in-progress OIDC authorization flow (`state`/`nonce`) stays valid.
    pub flow_ttl: Duration,
    /// How long a single-use desktop exchange code stays valid before `auth.sso.finish`.
    pub exchange_code_ttl: Duration,
    /// How long an OIDC discovery document stays cached in memory.
    pub discovery_cache_ttl: Duration,
    /// How long a provider's JWKS stays cached in memory before normal refresh.
    pub jwks_cache_ttl: Duration,
    /// Minimum time between forced JWKS refetches triggered by an unknown key ID or rotation.
    pub jwks_refetch_min_interval: Duration,
    /// Small clock skew tolerated on ID token `exp`, `iat`, and `nbf` claims.
    pub clock_skew: Duration,
}

impl Default for SsoOptions {
    fn default() -> Self {
        Self {
            public_url: None,
            verified_domains: Vec::new(),
            allow_private_ips: false,
            allowed_loopback_targets: Vec::new(),
            connect_timeout: Duration::from_secs(5),
            total_timeout: Duration::from_secs(10),
            max_header_bytes: 32 * 1024,
            max_body_bytes: 256 * 1024,
            flow_ttl: Duration::from_secs(10 * 60),
            exchange_code_ttl: Duration::from_secs(2 * 60),
            discovery_cache_ttl: Duration::from_secs(60 * 60),
            jwks_cache_ttl: Duration::from_secs(60 * 60),
            jwks_refetch_min_interval: Duration::from_secs(60),
            clock_skew: Duration::from_secs(60),
        }
    }
}

impl SsoOptions {
    /// Builds and validates [`SsoOptions`] from process configuration.
    ///
    /// # Errors
    ///
    /// When `RIVET_PUBLIC_URL` is malformed or insecure, or when `RIVET_SSO_VERIFIED_DOMAINS`
    /// contains a malformed entry, a public consumer email domain, or a domain assigned to two
    /// different organisations.
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        let public_url = config.public_url.as_deref().map(normalize_public_url).transpose()?;
        let mut verified_domains = Vec::new();
        let mut seen_domains: HashMap<String, String> = HashMap::new();
        for raw in &config.sso_verified_domains {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (org_raw, domain_raw) =
                trimmed.split_once(':').with_context(|| "RIVET_SSO_VERIFIED_DOMAINS entries must use <org_slug_or_id>:<domain> form")?;
            let org_key = org_raw.trim().to_ascii_lowercase();
            if org_key.is_empty() {
                bail!("RIVET_SSO_VERIFIED_DOMAINS entry is missing an organisation slug or ID");
            }
            let domain =
                normalize_domain(domain_raw).map_err(|e| anyhow::anyhow!("invalid domain in RIVET_SSO_VERIFIED_DOMAINS: {}", e.message))?;
            if let Some(existing) = seen_domains.insert(domain.clone(), org_key.clone())
                && existing != org_key
            {
                bail!("RIVET_SSO_VERIFIED_DOMAINS assigns {domain} to more than one organisation");
            }
            verified_domains.push((org_key, domain));
        }
        Ok(Self { public_url, verified_domains, allow_private_ips: config.sso_allow_private_ips, ..Self::default() })
    }
}

/// Validates and normalizes `RIVET_PUBLIC_URL`, stripping any trailing slash.
fn normalize_public_url(raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let url = Url::parse(trimmed).context("RIVET_PUBLIC_URL must be a valid URL")?;
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        bail!("RIVET_PUBLIC_URL must not include credentials, a query, or a fragment");
    }
    let is_loopback = match url.host() {
        Some(Host::Ipv4(v4)) => v4.is_loopback(),
        Some(Host::Ipv6(v6)) => v6.is_loopback(),
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => bail!("RIVET_PUBLIC_URL must include a host"),
    };
    match url.scheme() {
        "https" => {}
        "http" if is_loopback => {}
        _ => bail!("RIVET_PUBLIC_URL must use https:// (http:// is allowed only for loopback)"),
    }
    Ok(trimmed.to_owned())
}

/// Parsed fields we use from an OIDC Provider Metadata document (`/.well-known/openid-configuration`).
#[derive(Clone, Debug, Deserialize)]
struct DiscoveryDocument {
    /// Issuer identifier; must exactly equal the configured `issuer_url`.
    issuer: String,
    /// Browser authorization endpoint URL.
    authorization_endpoint: String,
    /// Back-channel token exchange endpoint URL.
    token_endpoint: String,
    /// Provider JSON Web Key Set URL.
    jwks_uri: String,
    /// Supported client authentication methods at `token_endpoint`.
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

/// Cached OIDC discovery document paired with its expiry time.
#[derive(Clone, Debug)]
struct CachedDiscovery {
    /// Validated discovery metadata.
    doc: DiscoveryDocument,
    /// When this cache entry expires.
    expires_at: Timestamp,
}

/// Cached provider JWKS paired with fetch and expiry timestamps for rate-limited rotation refreshes.
#[derive(Clone, Debug)]
struct CachedJwks {
    /// Parsed asymmetric signing keys.
    set: JwkSet,
    /// When this JWKS was fetched, used to throttle rotation-triggered refetches.
    fetched_at: Timestamp,
    /// When this cache entry expires naturally.
    expires_at: Timestamp,
}

/// Shared OpenID Connect runtime state attached to [`App`].
pub struct SsoRuntime {
    /// Configured timeouts, TTLs, public URL, and address policy.
    options: SsoOptions,
    /// Lowercase `domain -> lowercase org_slug_or_id` lookup map built from `options.verified_domains`.
    verified_domains: HashMap<String, String>,
    /// Reusable rustls connector with bundled Mozilla roots.
    tls: TlsConnector,
    /// In-memory discovery cache keyed by `issuer_url`.
    discovery_cache: Mutex<HashMap<String, CachedDiscovery>>,
    /// In-memory JWKS cache keyed by `jwks_uri`.
    jwks_cache: Mutex<HashMap<String, CachedJwks>>,
}

impl std::fmt::Debug for SsoRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SsoRuntime").field("options", &self.options).finish_non_exhaustive()
    }
}

impl SsoRuntime {
    /// Builds a new SSO runtime from `options`.
    #[must_use]
    pub fn new(options: SsoOptions) -> Self {
        let mut verified_domains = HashMap::with_capacity(options.verified_domains.len());
        for (org_key, domain) in &options.verified_domains {
            let org_norm = org_key.trim().to_ascii_lowercase();
            let domain_norm = domain.trim().to_ascii_lowercase();
            if !org_norm.is_empty() && !domain_norm.is_empty() {
                verified_domains.insert(domain_norm, org_norm);
            }
        }
        Self {
            options,
            verified_domains,
            tls: build_tls_connector(),
            discovery_cache: Mutex::new(HashMap::new()),
            jwks_cache: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the server's configured public base URL without a trailing slash, if set.
    #[must_use]
    pub fn public_url(&self) -> Option<&str> {
        self.options.public_url.as_deref()
    }

    /// Returns the server's fixed HTTPS callback URL when `RIVET_PUBLIC_URL` is configured.
    #[must_use]
    pub fn callback_url(&self) -> Option<String> {
        self.options.public_url.as_deref().map(|base| format!("{}{CALLBACK_PATH}", base.trim_end_matches('/')))
    }

    /// Returns `true` when the server operator confirmed `domain` for the organisation identified
    /// by `org_id` or `org_slug`.
    #[must_use]
    pub fn is_domain_verified(&self, org_id: OrgId, org_slug: &str, domain: &str) -> bool {
        let Some(owner) = self.verified_domains.get(&domain.to_ascii_lowercase()) else {
            return false;
        };
        owner == &org_id.to_string() || owner.eq_ignore_ascii_case(org_slug)
    }

    /// Returns all sorted lowercase domains confirmed by the server operator for `(org_id, org_slug)`.
    #[must_use]
    pub fn verified_domains_for_org(&self, org_id: OrgId, org_slug: &str) -> Vec<String> {
        let id_str = org_id.to_string();
        let mut out: Vec<String> = self
            .verified_domains
            .iter()
            .filter(|(_, owner)| owner.as_str() == id_str || owner.eq_ignore_ascii_case(org_slug))
            .map(|(domain, _)| domain.clone())
            .collect();
        out.sort_unstable();
        out
    }

    /// Builds an [`OidcFetchConfig`] snapshot from this runtime's options.
    fn fetch_config(&self) -> OidcFetchConfig {
        OidcFetchConfig {
            connect_timeout: self.options.connect_timeout,
            total_timeout: self.options.total_timeout,
            max_header_bytes: self.options.max_header_bytes,
            max_body_bytes: self.options.max_body_bytes,
            allow_private_ips: self.options.allow_private_ips,
            allowed_loopback_targets: self.options.allowed_loopback_targets.clone(),
        }
    }

    /// Loads and validates the provider's OIDC discovery document, using the in-memory cache when fresh.
    async fn discovery(&self, issuer_url: &str, now: Timestamp) -> Result<DiscoveryDocument> {
        {
            let guard = self.discovery_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cached) = guard.get(issuer_url)
                && cached.expires_at > now
            {
                return Ok(cached.doc.clone());
            }
        }
        let config = self.fetch_config();
        let discovery_url = format!("{}/.well-known/openid-configuration", issuer_url.trim_end_matches('/'));
        let bytes = get_json(&discovery_url, &self.tls, &config).await.map_err(|err| {
            tracing::warn!(reason = err.as_str(), "OIDC discovery fetch failed");
            provider_unreachable_error()
        })?;
        let doc: DiscoveryDocument = serde_json::from_slice(&bytes).map_err(|_| {
            tracing::warn!("OIDC discovery document could not be parsed");
            provider_unreachable_error()
        })?;
        // OIDC Discovery 1.0 Section 4.3: returned `issuer` must exactly match the configured issuer.
        if doc.issuer != issuer_url {
            tracing::warn!("OIDC discovery document issuer did not match configured issuer");
            return Err(ApiError::forbidden("Your identity provider's configuration didn't match its issuer URL.").into());
        }
        // Validate every endpoint advertised by the discovery document before trusting it.
        validate_provider_url(&doc.authorization_endpoint, &config)
            .and_then(|_| validate_provider_url(&doc.token_endpoint, &config))
            .and_then(|_| validate_provider_url(&doc.jwks_uri, &config))
            .map_err(|err| {
                tracing::warn!(reason = err.as_str(), "OIDC discovery advertised an invalid endpoint URL");
                provider_unreachable_error()
            })?;

        let expires_at = add_duration(now, self.options.discovery_cache_ttl);
        let mut guard = self.discovery_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MAX_CACHE_ENTRIES {
            guard.retain(|_, v| v.expires_at > now);
            if guard.len() >= MAX_CACHE_ENTRIES {
                guard.clear();
            }
        }
        guard.insert(issuer_url.to_owned(), CachedDiscovery { doc: doc.clone(), expires_at });
        Ok(doc)
    }

    /// Fetches the provider's JWKS, using the cache unless expired or `force_refresh` is requested
    /// and the minimum refetch interval has elapsed (rate-limiting key-rotation refetches).
    async fn jwks(&self, jwks_uri: &str, now: Timestamp, force_refresh: bool) -> Result<Option<JwkSet>> {
        let min_interval = SignedDuration::try_from(self.options.jwks_refetch_min_interval).unwrap_or(SignedDuration::from_secs(60));
        {
            let guard = self.jwks_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(cached) = guard.get(jwks_uri) {
                if !force_refresh && cached.expires_at > now {
                    return Ok(Some(cached.set.clone()));
                }
                if force_refresh && now.duration_since(cached.fetched_at) < min_interval {
                    // Refetched too recently: decline another outbound hit so unknown `kid` floods can't DoS the IdP.
                    return Ok(None);
                }
            }
        }

        let config = self.fetch_config();
        let bytes = get_json(jwks_uri, &self.tls, &config).await.map_err(|err| {
            tracing::warn!(reason = err.as_str(), "OIDC JWKS fetch failed");
            provider_unreachable_error()
        })?;
        let set = JwkSet::from_json(&bytes).map_err(|_| {
            tracing::warn!("OIDC JWKS document could not be parsed");
            provider_unreachable_error()
        })?;
        let expires_at = add_duration(now, self.options.jwks_cache_ttl);
        let mut guard = self.jwks_cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MAX_CACHE_ENTRIES {
            guard.retain(|_, v| v.expires_at > now);
            if guard.len() >= MAX_CACHE_ENTRIES {
                guard.clear();
            }
        }
        guard.insert(jwks_uri.to_owned(), CachedJwks { set: set.clone(), fetched_at: now, expires_at });
        Ok(Some(set))
    }
}

/// Registers the SSO RPC methods of [`rivet_core::sso`].
#[must_use]
pub fn routes(rpc: Rpc) -> Rpc {
    rpc.on(get_provider).on(set_provider).on(delete_provider).on(start).on(finish)
}

/// Registers the fixed HTTP callback endpoint (`/auth/sso/callback`) for identity providers.
pub fn http_routes() -> Router<App> {
    Router::new().route(CALLBACK_PATH, get(callback))
}

/// Password-based action checked against an organisation's `required` SSO policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PasswordAction {
    /// Signing in with a password or finishing a password two-factor challenge.
    SignIn,
    /// Creating a new password account with `accounts.signUp`.
    SignUp,
    /// Requesting or completing a password reset.
    PasswordReset,
    /// Changing an existing password.
    ChangePassword,
}

/// Computes the deterministic 64-bit Postgres transaction advisory lock key for an email domain.
///
/// # Global lock order
///
/// Every transaction that touches SSO policy, SCIM provisioning, password sessions, accounts, and
/// workspaces must acquire locks strictly in this ascending order so no two transactions can
/// deadlock:
///
/// 1. **Domain advisory lock** (`pg_advisory_xact_lock_shared` in password, account, and SCIM user
///    paths; `pg_advisory_xact_lock` in `sso.setProvider` / `sso.deleteProvider`, taken in
///    ascending sorted domain order when locking more than one domain).
/// 2. **Organisation row** (`organizations ... for update`, taken in `sso.setProvider`,
///    `sso.deleteProvider`, `scim.createToken`, and `scim.revokeToken`).
/// 3. **Account row(s)** (`accounts ... for update`, ordered by `id` when locking more than one).
/// 4. **Account / SSO / SCIM child rows** (`two_factor_challenges`, `account_codes`,
///    `sso_providers`, `sso_domains`, `sso_identities`, `sessions`, `scim_tokens`, `scim_users`).
/// 5. **Workspace row(s)** (`workspaces ... for no key update`, ordered strictly by ascending `id`
///    via [`Change`] and [`Change::advance_workspace`]), which serialize workspace-scoped tables
///    (`members`, `user_groups`, `scim_groups`, `group_members`, `invites`, `events`, `audit_logs`).
/// 6. **App event delivery rows** (`app_event_subscriptions` -> `app_event_deliveries` ->
///    `app_event_secrets`). Both workspace-change handlers (`apps.setEvents`,
///    `apps.setEventsPaused`, `apps.removeEvents`) and background workers (`ingest_one_subscription`,
///    `finish_delivery`) lock `app_event_subscriptions` before `app_event_deliveries` before
///    `app_event_secrets` so cascade deletes never deadlock with delivery completion.
#[must_use]
pub(crate) fn domain_lock_key(domain: &str) -> i64 {
    let mut hasher = Sha256::new();
    hasher.update(b"rivet:sso:domain_lock:v1:");
    hasher.update(domain.trim().to_ascii_lowercase().as_bytes());
    let digest = hasher.finalize();
    i64::from_be_bytes([digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7]])
}

/// Takes a shared transaction-scoped advisory lock on `email`'s domain.
///
/// Call this **before** locking any `accounts` or `workspaces` row inside every transaction that
/// checks `required` SSO or inserts a password session. Concurrent sign-ins in the same domain
/// share this lock without waiting on each other, while `sso.setProvider` takes the matching
/// exclusive lock so no password session can slip past a concurrent `required = true` update.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn lock_domain_shared(tx: &mut PgConnection, email: &str) -> Result<()> {
    let Some(domain) = email_domain(email) else {
        return Ok(());
    };
    sqlx::query("select pg_advisory_xact_lock_shared($1)").bind(domain_lock_key(&domain)).execute(tx).await?;
    Ok(())
}

/// Takes shared transaction-scoped advisory locks on `domains` in deterministic sorted order.
///
/// Must be called before acquiring any `organizations`, `accounts`, or `workspaces` locks.
///
/// # Errors
///
/// When Postgres fails.
pub(crate) async fn lock_domains_shared(tx: &mut PgConnection, domains: &[String]) -> Result<()> {
    let mut sorted: Vec<&str> = domains.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    for domain in sorted {
        sqlx::query("select pg_advisory_xact_lock_shared($1)").bind(domain_lock_key(domain)).execute(&mut *tx).await?;
    }
    Ok(())
}

/// Takes exclusive transaction-scoped advisory locks on `domains` in deterministic sorted order.
///
/// Must be called before acquiring any `organizations`, `accounts`, or `workspaces` locks.
async fn lock_domains_exclusive(tx: &mut PgConnection, domains: &[String]) -> Result<()> {
    let mut sorted: Vec<&str> = domains.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    for domain in sorted {
        sqlx::query("select pg_advisory_xact_lock($1)").bind(domain_lock_key(domain)).execute(&mut *tx).await?;
    }
    Ok(())
}

/// What one run of [`sweep_once`] removed from expired SSO tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Expired `sso_flows` rows deleted (both abandoned and consumed).
    pub expired_flows: u64,
    /// Expired `sso_exchange_codes` rows deleted (both unused and used).
    pub expired_codes: u64,
}

/// Deletes up to a bounded number of expired `sso_flows` and `sso_exchange_codes` rows.
///
/// Safe to run on several servers at once: each batch locks candidate rows with
/// `for update skip locked` using the `expires_at` indexes. Like file sweeps, this does not go
/// through a workspace [`Change`] because these rows are ephemeral sign-in state outside every
/// workspace event log.
///
/// # Errors
///
/// When Postgres fails.
pub async fn sweep_once(app: &App) -> Result<SweepReport> {
    let now_sql = jiff_sqlx::Timestamp::from(app.now());
    let mut report = SweepReport::default();

    for _ in 0..MAX_SWEEP_BATCHES {
        if app.drain.is_stopping() {
            return Ok(report);
        }
        let removed: i64 = sqlx::query_scalar(
            "with expired as (
                 select id
                   from sso_flows
                  where expires_at <= $1
                  order by expires_at
                  limit $2
                  for update skip locked
             ),
             removed as (
                 delete from sso_flows where id in (select id from expired)
                 returning 1
             )
             select count(*) from removed",
        )
        .bind(now_sql)
        .bind(SWEEP_BATCH)
        .fetch_one(&app.db)
        .await?;
        report.expired_flows += u64::try_from(removed).unwrap_or_default();
        if removed < SWEEP_BATCH {
            break;
        }
    }

    for _ in 0..MAX_SWEEP_BATCHES {
        if app.drain.is_stopping() {
            return Ok(report);
        }
        let removed: i64 = sqlx::query_scalar(
            "with expired as (
                 select id
                   from sso_exchange_codes
                  where expires_at <= $1
                  order by expires_at
                  limit $2
                  for update skip locked
             ),
             removed as (
                 delete from sso_exchange_codes where id in (select id from expired)
                 returning 1
             )
             select count(*) from removed",
        )
        .bind(now_sql)
        .bind(SWEEP_BATCH)
        .fetch_one(&app.db)
        .await?;
        report.expired_codes += u64::try_from(removed).unwrap_or_default();
        if removed < SWEEP_BATCH {
            break;
        }
    }

    Ok(report)
}

/// Periodically runs [`sweep_once`] in the background, stopping cleanly between passes on drain.
pub(crate) async fn run_sweep(app: App) {
    let _worker_guard = app.drain.track_worker();
    loop {
        let next_run = add_duration(app.now(), SWEEP_INTERVAL);
        tokio::select! {
            biased;
            () = app.drain.wait_stopping() => return,
            () = app.clock.sleep_until(next_run) => {}
        }
        if app.db.is_closed() || app.drain.is_stopping() {
            return;
        }
        let span = tracing::info_span!("worker.run", worker = Worker::SsoSweep.as_str());
        match sweep_once(&app).instrument(span).await {
            Ok(_) => app.metrics.record_worker_run(Worker::SsoSweep, true),
            Err(error) => {
                if app.db.is_closed() {
                    return;
                }
                app.metrics.record_worker_run(Worker::SsoSweep, false);
                tracing::warn!(%error, "SSO expiry sweep failed");
            }
        }
    }
}

/// Checks whether a password action is allowed for `email`, refusing covered accounts when a
/// verified SSO provider requires single sign-on (except break-glass organisation owners).
///
/// # Errors
///
/// Returns [`ErrorCode::Forbidden`] with a plain sentence explaining what to do when `email`'s
/// domain requires SSO and `account_id` is not an owner of that organisation.
pub(crate) async fn require_password_allowed(
    app: &App,
    db: &mut PgConnection,
    email: &str,
    account_id: Option<AccountId>,
    action: PasswordAction,
) -> Result<()> {
    let Some(domain) = email_domain(email) else {
        return Ok(());
    };
    let required_org: Option<(OrgId, String)> = sqlx::query_as(
        "select p.org_id, o.slug
           from sso_domains d
           join sso_providers p on p.id = d.provider_id
           join organizations o on o.id = p.org_id
          where d.domain = $1::citext and p.required",
    )
    .bind(&domain)
    .fetch_optional(&mut *db)
    .await?;
    let Some((org_id, org_slug)) = required_org else {
        return Ok(());
    };
    if !app.sso.is_domain_verified(org_id, &org_slug, &domain) {
        return Ok(());
    }
    if let Some(account_id) = account_id {
        let is_break_glass_owner: bool =
            sqlx::query_scalar("select exists(select from org_members where org_id = $1 and account_id = $2 and role = 'owner')")
                .bind(org_id)
                .bind(account_id)
                .fetch_one(&mut *db)
                .await?;
        if is_break_glass_owner {
            return Ok(());
        }
    }
    let msg = match action {
        PasswordAction::SignIn => "Your organisation requires single sign-on. Sign in with your company account instead.",
        PasswordAction::SignUp => {
            "Your organisation requires single sign-on. Sign in with your company account instead of creating a password."
        }
        PasswordAction::PasswordReset => {
            "Your organisation requires single sign-on, so passwords can't be reset. Sign in with your company account instead."
        }
        PasswordAction::ChangePassword => "Your organisation requires single sign-on, so you can't use a password.",
    };
    Err(ApiError::forbidden(msg).into())
}

/// Stored row from `sso_providers` joined with its organisation slug.
#[derive(Debug, sqlx::FromRow)]
struct ProviderRow {
    /// Provider ID.
    id: SsoProviderId,
    /// Owning organisation ID.
    org_id: OrgId,
    /// Owning organisation slug.
    org_slug: String,
    /// Configured OIDC issuer URL.
    issuer_url: String,
    /// Configured OAuth 2.0 client ID.
    client_id: String,
    /// Encrypted client secret ciphertext, if configured.
    client_secret: Option<Vec<u8>>,
    /// Whether new people get an account automatically.
    auto_provision: bool,
    /// Optional workspace that new SSO sign-ins join automatically.
    default_workspace_id: Option<WorkspaceId>,
    /// Whether password sign-in is refused for covered domains.
    required: bool,
    /// Creation timestamp.
    created_at: jiff_sqlx::Timestamp,
    /// Last update timestamp.
    updated_at: jiff_sqlx::Timestamp,
}

impl ProviderRow {
    /// Converts this database row and its sorted domain list into the public [`SsoProvider`] DTO,
    /// exposing only whether a client secret is set.
    fn into_public(self, domains: Vec<String>, callback_url: Option<String>) -> SsoProvider {
        SsoProvider {
            id: self.id,
            org_id: self.org_id,
            org_slug: self.org_slug,
            issuer_url: self.issuer_url,
            client_id: self.client_id,
            has_client_secret: self.client_secret.is_some(),
            domains,
            auto_provision: self.auto_provision,
            default_workspace_id: self.default_workspace_id,
            required: self.required,
            callback_url,
            created_at: self.created_at.to_jiff(),
            updated_at: self.updated_at.to_jiff(),
        }
    }
}

/// Ensures `account` is an admin or owner of `org_id` and returns the organisation's slug.
///
/// # Errors
///
/// Returns [`ErrorCode::Forbidden`] when `account` is not an admin or owner of `org_id`.
pub(crate) async fn require_org_admin(db: &mut PgConnection, org_id: OrgId, account: AccountId) -> Result<String> {
    let row: Option<(String,)> = sqlx::query_as(
        "select o.slug
           from organizations o
           join org_members om on om.org_id = o.id
          where o.id = $1 and om.account_id = $2 and om.role in ('admin', 'owner')",
    )
    .bind(org_id)
    .bind(account)
    .fetch_optional(db)
    .await?;
    row.map(|(slug,)| slug).ok_or_else(|| ApiError::forbidden("Only an organisation's admins can manage single sign-on.").into())
}

/// Fetches the sorted email domains attached to `provider_id`.
async fn fetch_provider_domains(db: &mut PgConnection, provider_id: SsoProviderId) -> Result<Vec<String>> {
    let domains: Vec<String> = sqlx::query_scalar("select domain::text from sso_domains where provider_id = $1 order by domain")
        .bind(provider_id)
        .fetch_all(db)
        .await?;
    Ok(domains)
}

/// Locks every workspace in `org_id` where `account` is a member (in ascending `workspace_id`
/// order, matching Tier 5 of the global lock order), writes an audit row to each through a
/// [`Change`] using [`record_audit`], and commits `tx` atomically so the organisation action and
/// its audit entries succeed or fail together.
///
/// # Errors
///
/// When Postgres fails.
#[expect(clippy::too_many_arguments, reason = "forwards the audit fields alongside the open transaction")]
pub(crate) async fn commit_with_org_audit(
    app: &App,
    mut tx: Transaction<'static, Postgres>,
    org_id: OrgId,
    account: AccountId,
    action: &str,
    target_kind: &str,
    target_id: Option<Uuid>,
    details: Value,
    now: Timestamp,
) -> Result<()> {
    // Lock all target workspace rows in deterministic order with `for no key update`, matching
    // `Change::within`, before handing `tx` to `Change` so every workspace write stays serialized
    // with live traffic and commits in the exact same transaction as the organisation change.
    let memberships: Vec<(WorkspaceId, MemberId)> = sqlx::query_as(
        "select m.workspace_id, m.id
           from members m
           join workspaces w on w.id = m.workspace_id
          where w.org_id = $1 and m.account_id = $2
          order by m.workspace_id
          for no key update of w",
    )
    .bind(org_id)
    .bind(account)
    .fetch_all(&mut *tx)
    .await?;
    let Some(&(first_workspace, _)) = memberships.first() else {
        tx.commit().await?;
        return Ok(());
    };
    let mut change = Change::within(app, tx, first_workspace).await?;
    for (workspace_id, member_id) in memberships {
        record_audit(&mut change, workspace_id, member_id, action, target_kind, target_id, details.clone(), now).await?;
    }
    change.commit().await?;
    Ok(())
}

/// Handles `sso.getProvider`: returns the organisation's SSO provider (never the secret) and verified domains.
async fn get_provider(app: App, caller: SignedIn, req: GetProvider) -> Result<GetProviderOutput> {
    let mut tx = app.snapshot().await?;
    let org_slug = require_org_admin(&mut tx, req.org_id, caller.account).await?;
    let row: Option<ProviderRow> = sqlx::query_as(
        "select p.id, p.org_id, o.slug as org_slug, p.issuer_url, p.client_id, p.client_secret,
                p.auto_provision, p.default_workspace_id, p.required, p.created_at, p.updated_at
           from sso_providers p
           join organizations o on o.id = p.org_id
          where p.org_id = $1",
    )
    .bind(req.org_id)
    .fetch_optional(&mut *tx)
    .await?;
    let callback_url = app.sso.callback_url();
    let provider = match row {
        Some(row) => {
            let domains = fetch_provider_domains(&mut tx, row.id).await?;
            Some(row.into_public(domains, callback_url.clone()))
        }
        None => None,
    };
    tx.commit().await?;
    let verified_domains = app.sso.verified_domains_for_org(req.org_id, &org_slug);
    Ok(GetProviderOutput { provider, verified_domains, callback_url })
}

/// Handles `sso.setProvider`: creates or updates an organisation's OpenID Connect provider.
async fn set_provider(app: App, caller: SignedIn, req: SetProvider) -> Result<SsoProvider> {
    let issuer_url = validate_issuer_url(&req.issuer_url, &app.sso.fetch_config())?;
    let client_id = req.client_id.trim().to_owned();
    if client_id.is_empty() || client_id.chars().count() > MAX_CLIENT_ID_LEN || client_id.chars().any(char::is_control) {
        return Err(ApiError::invalid(format!("Enter a valid client ID, in up to {MAX_CLIENT_ID_LEN} characters.")).into());
    }
    if req.domains.is_empty() || req.domains.len() > MAX_SSO_DOMAINS {
        return Err(ApiError::invalid(format!("Choose between 1 and {MAX_SSO_DOMAINS} company email domains.")).into());
    }
    let mut domains = Vec::with_capacity(req.domains.len());
    for raw in &req.domains {
        domains.push(normalize_domain(raw)?);
    }
    domains.sort_unstable();
    domains.dedup();

    let encrypted_new_secret = match &req.client_secret {
        Update::Keep => None,
        Update::Clear => Some(None),
        Update::Set(secret) => {
            if secret.expose().trim().is_empty() {
                return Err(ApiError::invalid("Enter a non-empty client secret, or clear it instead.").into());
            }
            let key = app
                .secret_key
                .as_ref()
                .ok_or_else(|| ApiError::forbidden("Storing an SSO client secret requires RIVET_SECRET_KEY to be set on this server."))?;
            Some(Some(key.encrypt_sso(req.org_id, AAD_CLIENT_SECRET, secret.expose().as_bytes())?))
        }
    };

    // Pre-check admin access so unauthorised callers cannot acquire domain advisory locks.
    {
        let mut conn = app.db.acquire().await?;
        require_org_admin(&mut conn, req.org_id, caller.account).await?;
    }

    let now = app.now();
    let now_sql = jiff_sqlx::Timestamp::from(now);
    // Lock all domains involved (existing + new) exclusively at Tier 1 BEFORE locking the
    // organisation (Tier 2), accounts (Tier 3), or workspaces (Tier 5). Retry once if a concurrent
    // update on this org added another domain before we locked the organisation row.
    let (mut tx, org_slug) = loop {
        let mut lock_domains: Vec<String> =
            sqlx::query_scalar("select domain::text from sso_domains where org_id = $1").bind(req.org_id).fetch_all(&app.db).await?;
        lock_domains.extend(domains.iter().cloned());
        lock_domains.sort_unstable();
        lock_domains.dedup();

        let mut tx = app.begin_db().await?;
        lock_domains_exclusive(&mut tx, &lock_domains).await?;
        let org_slug = require_org_admin(&mut tx, req.org_id, caller.account).await?;
        sqlx::query("select id from organizations where id = $1 for update").bind(req.org_id).execute(&mut *tx).await?;
        let current_domains: Vec<String> =
            sqlx::query_scalar("select domain::text from sso_domains where org_id = $1").bind(req.org_id).fetch_all(&mut *tx).await?;
        if current_domains.iter().all(|d| lock_domains.binary_search(d).is_ok()) {
            break (tx, org_slug);
        }
        tx.rollback().await?;
    };

    for domain in &domains {
        if !app.sso.is_domain_verified(req.org_id, &org_slug, domain) {
            return Err(ApiError::forbidden(format!(
                "The domain {domain} isn't verified for this organisation. Ask the server operator to add it to RIVET_SSO_VERIFIED_DOMAINS."
            ))
            .into());
        }
    }

    if let Some(ws_id) = req.default_workspace_id {
        let belongs: bool = sqlx::query_scalar("select exists(select from workspaces where id = $1 and org_id = $2)")
            .bind(ws_id)
            .bind(req.org_id)
            .fetch_one(&mut *tx)
            .await?;
        if !belongs {
            return Err(ApiError::not_found("That default workspace doesn't belong to this organisation.").into());
        }
    }

    if req.required {
        // Lock owner rows and confirm at least one org owner has a password for break-glass access.
        let owner_has_password: Vec<bool> = sqlx::query_scalar(
            "select a.password_hash is not null
               from org_members om
               join accounts a on a.id = om.account_id
              where om.org_id = $1 and om.role = 'owner'
              order by om.account_id
              for update of a",
        )
        .bind(req.org_id)
        .fetch_all(&mut *tx)
        .await?;
        if !owner_has_password.into_iter().any(|has| has) {
            return Err(ApiError::invalid(
                "At least one organisation owner must have a password set before requiring single sign-on, so your company can't be locked out.",
            )
            .into());
        }
    }

    let existing: Option<ProviderRow> = sqlx::query_as(
        "select p.id, p.org_id, o.slug as org_slug, p.issuer_url, p.client_id, p.client_secret,
                p.auto_provision, p.default_workspace_id, p.required, p.created_at, p.updated_at
           from sso_providers p
           join organizations o on o.id = p.org_id
          where p.org_id = $1
          for update of p",
    )
    .bind(req.org_id)
    .fetch_optional(&mut *tx)
    .await?;

    let (provider_id, action, next_secret, issuer_changed) = match existing {
        Some(prev) => {
            let secret = match encrypted_new_secret {
                Some(replacement) => replacement,
                None => prev.client_secret,
            };
            let issuer_changed = prev.issuer_url != issuer_url;
            (prev.id, "sso.provider_updated", secret, issuer_changed)
        }
        None => {
            let secret = encrypted_new_secret.flatten();
            (SsoProviderId::new(), "sso.provider_configured", secret, false)
        }
    };

    let row: ProviderRow = sqlx::query_as(
        "insert into sso_providers (id, org_id, issuer_url, client_id, client_secret, auto_provision,
                                    default_workspace_id, required, created_at, updated_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $9)
         on conflict (org_id) do update
            set issuer_url = excluded.issuer_url,
                client_id = excluded.client_id,
                client_secret = excluded.client_secret,
                auto_provision = excluded.auto_provision,
                default_workspace_id = excluded.default_workspace_id,
                required = excluded.required,
                updated_at = excluded.updated_at
         returning id, org_id, $10::text as org_slug, issuer_url, client_id, client_secret,
                   auto_provision, default_workspace_id, required, created_at, updated_at",
    )
    .bind(provider_id)
    .bind(req.org_id)
    .bind(&issuer_url)
    .bind(&client_id)
    .bind(next_secret.as_deref())
    .bind(req.auto_provision)
    .bind(req.default_workspace_id)
    .bind(req.required)
    .bind(now_sql)
    .bind(&org_slug)
    .fetch_one(&mut *tx)
    .await?;

    if issuer_changed {
        // Switching issuers invalidates links and in-flight flows from the previous issuer.
        sqlx::query("delete from sso_identities where provider_id = $1 and issuer <> $2")
            .bind(provider_id)
            .bind(&issuer_url)
            .execute(&mut *tx)
            .await?;
        sqlx::query("delete from sso_flows where provider_id = $1").bind(provider_id).execute(&mut *tx).await?;
        sqlx::query("delete from sso_exchange_codes where provider_id = $1").bind(provider_id).execute(&mut *tx).await?;
    }

    sqlx::query("delete from sso_domains where provider_id = $1").bind(provider_id).execute(&mut *tx).await?;
    for domain in &domains {
        let added = sqlx::query("insert into sso_domains (domain, provider_id, org_id) values ($1, $2, $3)")
            .bind(domain)
            .bind(provider_id)
            .bind(req.org_id)
            .execute(&mut *tx)
            .await;
        if let Err(error) = added {
            if is_duplicate(&error, "sso_domains_pkey") {
                return Err(ApiError::conflict("That email domain is already used by another organisation.").into());
            }
            return Err(error.into());
        }
    }

    // When `required` is on, end existing password sessions, 2FA challenges, and reset codes for
    // covered non-owner accounts; break-glass organisation owners keep their password sessions.
    let ended_sessions: Vec<SessionId> = if req.required {
        let covered_accounts: Vec<AccountId> = sqlx::query_scalar(
            "select a.id
               from accounts a
              where lower(split_part(a.email::text, '@', 2)) = any($1)
                and not exists (
                    select from org_members om
                     where om.org_id = $2 and om.account_id = a.id and om.role = 'owner'
                )",
        )
        .bind(&domains)
        .bind(req.org_id)
        .fetch_all(&mut *tx)
        .await?;
        if covered_accounts.is_empty() {
            Vec::new()
        } else {
            sqlx::query("delete from two_factor_challenges where account_id = any($1)").bind(&covered_accounts).execute(&mut *tx).await?;
            sqlx::query(
                "update account_codes set used_at = $2
                  where account_id = any($1) and purpose = 'reset_password' and used_at is null",
            )
            .bind(&covered_accounts)
            .bind(now_sql)
            .execute(&mut *tx)
            .await?;
            sqlx::query_scalar("delete from sessions where account_id = any($1) and auth_method = 'password' returning id")
                .bind(&covered_accounts)
                .fetch_all(&mut *tx)
                .await?
        }
    } else {
        Vec::new()
    };

    // Never write `client_secret` into the audit log.
    let details = json!({
        "issuer_url": issuer_url,
        "client_id": client_id,
        "has_client_secret": row.client_secret.is_some(),
        "domains": domains,
        "auto_provision": req.auto_provision,
        "default_workspace_id": req.default_workspace_id,
        "required": req.required,
    });
    commit_with_org_audit(&app, tx, req.org_id, caller.account, action, "sso_provider", Some(provider_id.0), details, now).await?;

    if !ended_sessions.is_empty() {
        app.bus.publish(Notice::SessionsEnded { sessions: ended_sessions }).await;
    }
    Ok(row.into_public(domains, app.sso.callback_url()))
}

/// Handles `sso.deleteProvider`: removes an organisation's OpenID Connect provider.
async fn delete_provider(app: App, caller: SignedIn, req: DeleteProvider) -> Result<Empty> {
    {
        let mut conn = app.db.acquire().await?;
        require_org_admin(&mut conn, req.org_id, caller.account).await?;
    }
    let now = app.now();
    let mut tx = loop {
        let mut lock_domains: Vec<String> =
            sqlx::query_scalar("select domain::text from sso_domains where org_id = $1").bind(req.org_id).fetch_all(&app.db).await?;
        lock_domains.sort_unstable();
        lock_domains.dedup();

        let mut tx = app.begin_db().await?;
        lock_domains_exclusive(&mut tx, &lock_domains).await?;
        require_org_admin(&mut tx, req.org_id, caller.account).await?;
        sqlx::query("select id from organizations where id = $1 for update").bind(req.org_id).execute(&mut *tx).await?;
        let current_domains: Vec<String> =
            sqlx::query_scalar("select domain::text from sso_domains where org_id = $1").bind(req.org_id).fetch_all(&mut *tx).await?;
        if current_domains.iter().all(|d| lock_domains.binary_search(d).is_ok()) {
            break tx;
        }
        tx.rollback().await?;
    };
    let removed: Option<SsoProviderId> =
        sqlx::query_scalar("delete from sso_providers where org_id = $1 returning id").bind(req.org_id).fetch_optional(&mut *tx).await?;
    let Some(provider_id) = removed else {
        return Err(ApiError::not_found("Single sign-on isn't set up for this organisation.").into());
    };
    commit_with_org_audit(
        &app,
        tx,
        req.org_id,
        caller.account,
        "sso.provider_deleted",
        "sso_provider",
        Some(provider_id.0),
        json!({}),
        now,
    )
    .await?;
    Ok(Empty {})
}

/// Validates a configured OpenID Connect issuer URL (HTTPS, no query/fragment, bounded length).
fn validate_issuer_url(raw: &str, config: &OidcFetchConfig) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_ISSUER_URL_LEN {
        return Err(ApiError::invalid("Enter a valid OpenID Connect issuer URL, such as https://acme.okta.com.").into());
    }
    let url = validate_provider_url(trimmed, config)
        .map_err(|_| ApiError::invalid("Enter a valid HTTPS OpenID Connect issuer URL, such as https://acme.okta.com."))?;
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ApiError::invalid("The issuer URL must not include a query string or fragment.").into());
    }
    Ok(trimmed.to_owned())
}

/// Minimal provider details needed to start an authorization flow.
#[derive(Debug, sqlx::FromRow)]
struct StartProviderRow {
    /// Provider ID.
    id: SsoProviderId,
    /// Owning organisation ID.
    org_id: OrgId,
    /// Owning organisation slug.
    org_slug: String,
    /// Configured OIDC issuer URL.
    issuer_url: String,
    /// Configured OAuth 2.0 client ID.
    client_id: String,
}

/// Handles `auth.sso.start`: creates a short-lived single-use OIDC flow and returns the provider's
/// authorization URL to open in the system browser.
///
/// Looks up providers strictly by email domain or organisation slug, never checking `accounts`,
/// so answers never reveal whether an email address has a Rivet account.
async fn start(app: App, caller: Anyone, req: Start) -> Result<StartOutput> {
    app.limits.check(Bucket::SignInIp, &limits::ip_key(caller.ip)).await?;
    let callback_url = app
        .sso
        .callback_url()
        .ok_or_else(|| ApiError::forbidden("Single sign-on isn't enabled on this server. Ask an administrator to set RIVET_PUBLIC_URL."))?;
    validate_pkce_challenge(&req.code_challenge)?;
    let redirect_uri = validate_loopback_redirect_uri(&req.redirect_uri)?;

    let no_provider = || ApiError::not_found("No single sign-on provider is set up for that address or organisation.");

    let (provider, login_hint) = match (req.email.as_deref(), req.org_slug.as_deref()) {
        (Some(raw_email), None) => {
            let email = tidy_email(raw_email)?;
            app.limits.check(Bucket::SignInAccount, &email).await?;
            let domain = email_domain(&email).ok_or_else(no_provider)?;
            let row: Option<StartProviderRow> = sqlx::query_as(
                "select p.id, p.org_id, o.slug as org_slug, p.issuer_url, p.client_id
                   from sso_domains d
                   join sso_providers p on p.id = d.provider_id
                   join organizations o on o.id = p.org_id
                  where d.domain = $1::citext",
            )
            .bind(&domain)
            .fetch_optional(&app.db)
            .await?;
            let row = row.filter(|r| app.sso.is_domain_verified(r.org_id, &r.org_slug, &domain)).ok_or_else(no_provider)?;
            (row, Some(email))
        }
        (None, Some(raw_slug)) => {
            let slug = raw_slug.trim().to_ascii_lowercase();
            if slug.is_empty() || slug.len() > 160 {
                return Err(ApiError::invalid("Enter a valid organisation slug.").into());
            }
            app.limits.check(Bucket::SignInAccount, &slug).await?;
            let row: Option<StartProviderRow> = sqlx::query_as(
                "select p.id, p.org_id, o.slug as org_slug, p.issuer_url, p.client_id
                   from organizations o
                   join sso_providers p on p.org_id = o.id
                  where o.slug = $1",
            )
            .bind(&slug)
            .fetch_optional(&app.db)
            .await?;
            (row.ok_or_else(no_provider)?, None)
        }
        _ => return Err(ApiError::invalid("Provide either your email address or your organisation slug.").into()),
    };

    let now = app.now();
    let discovery = app.sso.discovery(&provider.issuer_url, now).await?;

    let state = new_token("rvst");
    let nonce = new_token("rvno");
    let provider_verifier = new_token("rvpk");
    let provider_challenge = pkce_s256(provider_verifier.expose());

    let (stored_verifier, verifier_encrypted) = match &app.secret_key {
        Some(key) => (key.encrypt_sso(provider.org_id, AAD_PKCE_VERIFIER, provider_verifier.expose().as_bytes())?, true),
        None => (provider_verifier.expose().as_bytes().to_vec(), false),
    };

    let expires_at = add_duration(now, app.sso.options.flow_ttl);
    sqlx::query(
        "insert into sso_flows (id, provider_id, org_id, state_hash, nonce_hash, provider_verifier,
                                verifier_encrypted, app_challenge, app_redirect_uri, expires_at, created_at)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(Uuid::now_v7())
    .bind(provider.id)
    .bind(provider.org_id)
    .bind(&token_hash(state.expose())[..])
    .bind(&token_hash(nonce.expose())[..])
    .bind(&stored_verifier)
    .bind(verifier_encrypted)
    .bind(&req.code_challenge)
    .bind(&redirect_uri)
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(&app.db)
    .await?;

    let mut authorize = Url::parse(&discovery.authorization_endpoint).map_err(|_| provider_unreachable_error())?;
    {
        let mut pairs = authorize.query_pairs_mut();
        pairs
            .append_pair("response_type", "code")
            .append_pair("client_id", &provider.client_id)
            .append_pair("redirect_uri", &callback_url)
            .append_pair("scope", "openid email profile")
            .append_pair("state", state.expose())
            .append_pair("nonce", nonce.expose())
            .append_pair("code_challenge", &provider_challenge)
            .append_pair("code_challenge_method", "S256");
        if let Some(hint) = login_hint.as_deref() {
            pairs.append_pair("login_hint", hint);
        }
    }

    Ok(StartOutput { authorize_url: authorize.into() })
}

/// Query parameters received from the identity provider on `GET /auth/sso/callback`.
#[derive(Deserialize)]
struct CallbackQuery {
    /// Authorization code issued by the identity provider.
    code: Option<String>,
    /// Single-use CSRF/flow binding token echoed back by the provider.
    state: Option<String>,
    /// OAuth 2.0 error code when the user cancelled or the provider refused sign-in.
    error: Option<String>,
}

/// Consumed row returned atomically from `sso_flows` when `/auth/sso/callback` runs.
#[derive(Debug, sqlx::FromRow)]
struct ConsumedFlow {
    /// Target SSO provider ID.
    provider_id: SsoProviderId,
    /// Owning organisation ID.
    org_id: OrgId,
    /// SHA-256 hash of the expected `nonce` claim.
    nonce_hash: Vec<u8>,
    /// Server-to-provider PKCE verifier (encrypted if `verifier_encrypted` is `true`).
    provider_verifier: Vec<u8>,
    /// Whether `provider_verifier` is encrypted with `RIVET_SECRET_KEY`.
    verifier_encrypted: bool,
    /// Desktop app's PKCE S256 challenge.
    app_challenge: String,
    /// Validated loopback redirect URI for delivering the one-time exchange code.
    app_redirect_uri: String,
}

/// JSON response returned by the provider's OAuth 2.0 token endpoint.
#[derive(Deserialize)]
struct TokenEndpointResponse {
    /// Compact JWS OpenID Connect ID token.
    id_token: Option<String>,
}

/// Handles `GET /auth/sso/callback`: verifies the provider's answer, links or provisions the
/// account, issues a single-use exchange code, and redirects to the desktop app's loopback URL
/// with a plain HTML fallback telling the user to return to Rivet.
async fn callback(State(app): State<App>, caller: Anyone, Query(query): Query<CallbackQuery>) -> Response {
    if let Err(err) = app.limits.check(Bucket::SignInIp, &limits::ip_key(caller.ip)).await {
        return callback_error_response(StatusCode::TOO_MANY_REQUESTS, &error_sentence(&err));
    }
    match handle_callback(&app, query).await {
        Ok((redirect_to, code)) => callback_success_response(&redirect_to, code.expose()),
        Err(err) => {
            let status = match &err {
                crate::Error::Api(api) => match api.code {
                    ErrorCode::Invalid => StatusCode::BAD_REQUEST,
                    ErrorCode::Forbidden | ErrorCode::Unauthenticated => StatusCode::FORBIDDEN,
                    ErrorCode::NotFound => StatusCode::NOT_FOUND,
                    ErrorCode::Conflict => StatusCode::CONFLICT,
                    ErrorCode::RateLimited => StatusCode::TOO_MANY_REQUESTS,
                    _ => StatusCode::BAD_GATEWAY,
                },
                crate::Error::Internal(internal) => {
                    tracing::error!(%internal, "unexpected error in SSO callback");
                    StatusCode::INTERNAL_SERVER_ERROR
                }
            };
            callback_error_response(status, &error_sentence(&err))
        }
    }
}

/// Core callback logic returning `(validated_loopback_uri, one_time_exchange_code)` on success.
async fn handle_callback(app: &App, query: CallbackQuery) -> Result<(String, Secret)> {
    let callback_url = app
        .sso
        .callback_url()
        .ok_or_else(|| ApiError::forbidden("Single sign-on isn't enabled on this server. Ask an administrator to set RIVET_PUBLIC_URL."))?;
    let state = query
        .state
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_CALLBACK_PARAM_LEN)
        .ok_or_else(|| ApiError::invalid("That sign-in request isn't valid or has expired. Return to Rivet and try again."))?;

    let now = app.now();
    // Atomically consume the flow before any outbound HTTP call so a state can never be replayed
    // even if two callbacks race or the provider exchange fails later.
    let consumed: Option<ConsumedFlow> = sqlx::query_as(
        "update sso_flows
            set consumed_at = $2
          where state_hash = $1 and consumed_at is null and expires_at > $2
         returning provider_id, org_id, nonce_hash, provider_verifier, verifier_encrypted, app_challenge, app_redirect_uri",
    )
    .bind(&token_hash(state)[..])
    .bind(jiff_sqlx::Timestamp::from(now))
    .fetch_optional(&app.db)
    .await?;
    let flow =
        consumed.ok_or_else(|| ApiError::invalid("That sign-in request isn't valid or has expired. Return to Rivet and try again."))?;

    if query.error.is_some() {
        return Err(
            ApiError::forbidden("Sign-in was cancelled or refused by your identity provider. Return to Rivet and try again.").into()
        );
    }
    let code =
        query.code.as_deref().map(str::trim).filter(|c| !c.is_empty() && c.len() <= MAX_CALLBACK_PARAM_LEN).ok_or_else(|| {
            ApiError::invalid("Your identity provider didn't return an authorization code. Return to Rivet and try again.")
        })?;

    let provider: Option<ProviderRow> = sqlx::query_as(
        "select p.id, p.org_id, o.slug as org_slug, p.issuer_url, p.client_id, p.client_secret,
                p.auto_provision, p.default_workspace_id, p.required, p.created_at, p.updated_at
           from sso_providers p
           join organizations o on o.id = p.org_id
          where p.id = $1 and p.org_id = $2",
    )
    .bind(flow.provider_id)
    .bind(flow.org_id)
    .fetch_optional(&app.db)
    .await?;
    let provider = provider.ok_or_else(|| ApiError::not_found("Single sign-on is no longer configured for this organisation."))?;
    let provider_domains: Vec<String> =
        sqlx::query_scalar("select domain::text from sso_domains where provider_id = $1").bind(provider.id).fetch_all(&app.db).await?;

    let provider_verifier = if flow.verifier_encrypted {
        let key = app.secret_key.as_ref().ok_or_else(|| anyhow::anyhow!("RIVET_SECRET_KEY missing while decrypting PKCE verifier"))?;
        let plain = key.decrypt_sso(provider.org_id, AAD_PKCE_VERIFIER, &flow.provider_verifier)?;
        String::from_utf8(plain).map_err(|_| anyhow::anyhow!("stored PKCE verifier is not valid UTF-8"))?
    } else {
        String::from_utf8(flow.provider_verifier).map_err(|_| anyhow::anyhow!("stored PKCE verifier is not valid UTF-8"))?
    };

    let client_secret = match provider.client_secret.as_deref() {
        Some(blob) => {
            let key = app.secret_key.as_ref().ok_or_else(|| anyhow::anyhow!("RIVET_SECRET_KEY missing while decrypting client secret"))?;
            let plain = key.decrypt_sso(provider.org_id, AAD_CLIENT_SECRET, blob)?;
            Some(Secret::new(String::from_utf8(plain).map_err(|_| anyhow::anyhow!("stored SSO client secret is not valid UTF-8"))?))
        }
        None => None,
    };

    let discovery = app.sso.discovery(&provider.issuer_url, now).await?;
    let id_token =
        exchange_code_for_id_token(app, &discovery, &provider.client_id, client_secret.as_ref(), code, &callback_url, &provider_verifier)
            .await?;

    let nonce_hash: [u8; 32] = flow.nonce_hash.try_into().map_err(|_| anyhow::anyhow!("stored nonce hash has wrong length"))?;
    let verified =
        verify_id_token_with_rotation(app, &discovery.jwks_uri, &id_token, &provider.issuer_url, &provider.client_id, &nonce_hash, now)
            .await?;

    let exchange_code = complete_sso_identity(app, &provider, &provider_domains, &verified, &flow.app_challenge, app.now()).await?;

    Ok((flow.app_redirect_uri, exchange_code))
}

/// Calls the provider's token endpoint with the authorization code and PKCE verifier and extracts `id_token`.
async fn exchange_code_for_id_token(
    app: &App,
    discovery: &DiscoveryDocument,
    client_id: &str,
    client_secret: Option<&Secret>,
    code: &str,
    callback_url: &str,
    code_verifier: &str,
) -> Result<String> {
    // Use HTTP Basic auth (`client_secret_basic`, the OIDC default) unless the provider explicitly
    // advertises `client_secret_post` without `client_secret_basic`.
    let use_post_secret = !discovery.token_endpoint_auth_methods_supported.is_empty()
        && !discovery.token_endpoint_auth_methods_supported.iter().any(|m| m == "client_secret_basic")
        && discovery.token_endpoint_auth_methods_supported.iter().any(|m| m == "client_secret_post");

    // Build the form body in a block so `form_urlencoded::Serializer` (which is `!Send`) drops
    // before `.await` instead of living in the async state machine.
    let (body, basic_auth) = {
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("grant_type", "authorization_code")
            .append_pair("code", code)
            .append_pair("redirect_uri", callback_url)
            .append_pair("client_id", client_id)
            .append_pair("code_verifier", code_verifier);

        let basic_auth = match (client_secret, use_post_secret) {
            (Some(secret), true) => {
                form.append_pair("client_secret", secret.expose());
                None
            }
            (Some(secret), false) => {
                // RFC 6749 Section 2.3.1: URL-encode client_id and client_secret before base64.
                let encoded_id: String = form_urlencoded::byte_serialize(client_id.as_bytes()).collect();
                let encoded_secret: String = form_urlencoded::byte_serialize(secret.expose().as_bytes()).collect();
                Some(format!("Basic {}", STANDARD.encode(format!("{encoded_id}:{encoded_secret}"))))
            }
            (None, _) => None,
        };
        (form.finish().into_bytes(), basic_auth)
    };
    let response_bytes = post_form_json(&discovery.token_endpoint, body, basic_auth.as_deref(), &app.sso.tls, &app.sso.fetch_config())
        .await
        .map_err(|err| {
            tracing::warn!(reason = err.as_str(), "OIDC token exchange failed");
            match err {
                OidcFetchError::HttpStatus(_) => {
                    ApiError::forbidden("Your identity provider rejected the sign-in code. Return to Rivet and try again.")
                }
                _ => provider_unreachable_error(),
            }
        })?;
    let parsed: TokenEndpointResponse = serde_json::from_slice(&response_bytes).map_err(|_| {
        tracing::warn!("OIDC token response could not be parsed");
        provider_unreachable_error()
    })?;
    parsed.id_token.filter(|t| !t.is_empty()).ok_or_else(|| {
        tracing::warn!("OIDC token response omitted id_token");
        ApiError::forbidden("Your identity provider didn't return an ID token. Return to Rivet and try again.").into()
    })
}

/// Verifies `id_token` against the provider's JWKS, retrying once with a rate-limited JWKS refetch
/// if the signature fails (supporting seamless key rotation without allowing cache-busting DoS).
async fn verify_id_token_with_rotation(
    app: &App,
    jwks_uri: &str,
    id_token: &str,
    issuer: &str,
    client_id: &str,
    nonce_hash: &[u8; 32],
    now: Timestamp,
) -> Result<VerifiedIdToken> {
    let expectations = VerifyExpectations { issuer, client_id, nonce_hash, now, clock_skew: app.sso.options.clock_skew };
    let initial = app.sso.jwks(jwks_uri, now, false).await?.ok_or_else(provider_unreachable_error)?;
    match verify_id_token(id_token, &initial, &expectations) {
        Ok(verified) => Ok(verified),
        Err(JwtError::SignatureOrKeyMismatch) => {
            if let Some(refreshed) = app.sso.jwks(jwks_uri, now, true).await? {
                verify_id_token(id_token, &refreshed, &expectations).map_err(|_| invalid_id_token_error().into())
            } else {
                Err(invalid_id_token_error().into())
            }
        }
        Err(_) => Err(invalid_id_token_error().into()),
    }
}

/// Resolves or links `(issuer, subject)` to a Rivet account, checks deactivation and auto-join
/// rules, and issues a single-use exchange code inside one database transaction.
async fn complete_sso_identity(
    app: &App,
    provider: &ProviderRow,
    provider_domains: &[String],
    verified: &VerifiedIdToken,
    app_challenge: &str,
    now: Timestamp,
) -> Result<Secret> {
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let mut tx = app.db.begin().await?;

    // Identity is always `(issuer, subject)` first, never email alone.
    let linked: Option<AccountId> =
        sqlx::query_scalar("select account_id from sso_identities where provider_id = $1 and issuer = $2 and subject = $3")
            .bind(provider.id)
            .bind(&verified.issuer)
            .bind(&verified.subject)
            .fetch_optional(&mut *tx)
            .await?;

    // Sessions ended below, announced once the transaction is committed.
    let mut ended_sessions = Vec::new();
    let account_id = if let Some(account_id) = linked {
        // Lock the account row before any workspace lock to preserve global lock order, and confirm
        // the account's email domain is still covered and operator-verified for THIS provider.
        let account_email: String =
            sqlx::query_scalar("select email::text from accounts where id = $1 for update").bind(account_id).fetch_one(&mut *tx).await?;
        let domain =
            email_domain(&account_email).ok_or_else(|| ApiError::forbidden("Your email domain isn't allowed for this provider."))?;
        let domain_configured = provider_domains.iter().any(|d| d.eq_ignore_ascii_case(&domain));
        if !domain_configured || !app.sso.is_domain_verified(provider.org_id, &provider.org_slug, &domain) {
            return Err(ApiError::forbidden("Your email domain isn't verified for this organisation's single sign-on.").into());
        }
        check_not_deactivated_in_org(&mut tx, provider.org_id, account_id, now).await?;
        account_id
    } else {
        // First sign-in: require a verified email belonging to a domain confirmed for THIS org.
        if !verified.email_verified {
            return Err(
                ApiError::forbidden("Your identity provider must confirm your email address before you can sign in to Rivet.").into()
            );
        }
        let raw_email = verified.email.as_deref().ok_or_else(|| {
            ApiError::forbidden("Your identity provider didn't include your email address. Ask your admin to share the email scope.")
        })?;
        let email = tidy_email(raw_email)?;
        let domain = email_domain(&email).ok_or_else(|| ApiError::forbidden("Your email domain isn't allowed for this provider."))?;
        let domain_configured = provider_domains.iter().any(|d| d.eq_ignore_ascii_case(&domain));
        if !domain_configured || !app.sso.is_domain_verified(provider.org_id, &provider.org_slug, &domain) {
            return Err(ApiError::forbidden("Your email domain isn't verified for this organisation's single sign-on.").into());
        }

        let existing_account: Option<(AccountId, bool)> =
            sqlx::query_as("select id, email_verified_at is not null from accounts where email = $1::citext for update")
                .bind(&email)
                .fetch_optional(&mut *tx)
                .await?;
        let account_id = if let Some((account_id, email_confirmed)) = existing_account {
            check_not_deactivated_in_org(&mut tx, provider.org_id, account_id, now).await?;
            let existing_subject: Option<String> =
                sqlx::query_scalar("select subject from sso_identities where provider_id = $1 and account_id = $2")
                    .bind(provider.id)
                    .bind(account_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(other) = existing_subject
                && other != verified.subject
            {
                return Err(ApiError::conflict("This account is already linked to a different single sign-on identity.").into());
            }
            if !email_confirmed {
                ended_sessions = remove_unconfirmed_access(&mut tx, provider.org_id, account_id, now).await?;
            }
            sqlx::query("update accounts set email_verified_at = coalesce(email_verified_at, $2) where id = $1")
                .bind(account_id)
                .bind(now_sql)
                .execute(&mut *tx)
                .await?;
            account_id
        } else if provider.auto_provision {
            let new_id = AccountId::new();
            let display_name = derive_account_name(verified.display_name.as_deref(), &email);
            sqlx::query(
                "insert into accounts (id, email, name, password_hash, email_verified_at, created_at)
                 values ($1, $2, $3, null, $4, $4)",
            )
            .bind(new_id)
            .bind(&email)
            .bind(&display_name)
            .bind(now_sql)
            .execute(&mut *tx)
            .await?;
            new_id
        } else {
            return Err(ApiError::forbidden(
                "No Rivet account exists for your email address, and automatic account creation is turned off.",
            )
            .into());
        };

        let linked_row = sqlx::query(
            "insert into sso_identities (id, provider_id, account_id, issuer, subject, created_at)
             values ($1, $2, $3, $4, $5, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(provider.id)
        .bind(account_id)
        .bind(&verified.issuer)
        .bind(&verified.subject)
        .bind(now_sql)
        .execute(&mut *tx)
        .await;
        if let Err(error) = linked_row {
            if is_duplicate(&error, "sso_identities_provider_id_issuer_subject_key") {
                return Err(ApiError::conflict("That single sign-on identity is already linked to another account.").into());
            }
            if is_duplicate(&error, "sso_identities_provider_id_account_id_key") {
                return Err(ApiError::conflict("This account is already linked to a different single sign-on identity.").into());
            }
            return Err(error.into());
        }
        account_id
    };

    // Collect workspaces to auto-join or claim an unclaimed Slack-imported member in, strictly in
    // ascending `WorkspaceId` order to uphold Tier 5 of the global lock hierarchy.
    let account_email: String =
        sqlx::query_scalar("select email::text from accounts where id = $1").bind(account_id).fetch_one(&mut *tx).await?;
    let mut join_workspaces: Vec<WorkspaceId> = sqlx::query_scalar(
        "select m.workspace_id
           from members m
           join workspaces w on w.id = m.workspace_id
          where w.org_id = $1
            and m.imported_unclaimed
            and m.deactivated_at is null
            and m.import_email = $2::citext
            and not exists(
                select from members existing
                 where existing.workspace_id = m.workspace_id and existing.account_id = $3
            )
          order by m.workspace_id asc",
    )
    .bind(provider.org_id)
    .bind(&account_email)
    .bind(account_id)
    .fetch_all(&mut *tx)
    .await?;

    if let Some(ws_id) = provider.default_workspace_id
        && !join_workspaces.contains(&ws_id)
    {
        let already_has_row: bool = sqlx::query_scalar("select exists(select from members where workspace_id = $1 and account_id = $2)")
            .bind(ws_id)
            .bind(account_id)
            .fetch_one(&mut *tx)
            .await?;
        if !already_has_row {
            join_workspaces.push(ws_id);
        }
    }
    join_workspaces.sort_unstable();
    join_workspaces.dedup();

    let code = new_token("rvo");
    let expires_at = add_duration(now, app.sso.options.exchange_code_ttl);
    let code_hash = token_hash(code.expose());

    if let Some((&first_ws, rest_ws)) = join_workspaces.split_first() {
        let mut change = Change::within(app, tx, first_ws).await?;
        let member_id = workspaces::add_member_with_guest(
            &mut change,
            first_ws,
            account_id,
            Role::Member,
            now,
            None,
            &[],
            workspaces::ClaimPolicy::VerifiedOnly,
        )
        .await?;
        record_audit(
            &mut change,
            first_ws,
            member_id,
            "member.joined",
            "member",
            Some(member_id.0),
            json!({ "via": "sso", "provider_id": provider.id, "role": Role::Member }),
            now,
        )
        .await?;
        for &ws_id in rest_ws {
            change.advance_workspace(ws_id).await?;
            let member_id = workspaces::add_member_with_guest(
                &mut change,
                ws_id,
                account_id,
                Role::Member,
                now,
                None,
                &[],
                workspaces::ClaimPolicy::VerifiedOnly,
            )
            .await?;
            record_audit(
                &mut change,
                ws_id,
                member_id,
                "member.joined",
                "member",
                Some(member_id.0),
                json!({ "via": "sso", "provider_id": provider.id, "role": Role::Member }),
                now,
            )
            .await?;
        }
        insert_exchange_code(change.db(), &code_hash, account_id, provider.id, app_challenge, expires_at, now).await?;
        change.commit().await?;
    } else {
        insert_exchange_code(&mut tx, &code_hash, account_id, provider.id, app_challenge, expires_at, now).await?;
        tx.commit().await?;
    }

    if !ended_sessions.is_empty() {
        app.bus.publish(Notice::SessionsEnded { sessions: ended_sessions }).await;
    }
    Ok(code)
}

/// Removes every way into an account whose email address was never confirmed, and returns the
/// sessions it ended.
///
/// Anyone can sign up with someone else's address. Without this, a stranger who did so first would
/// keep a working password on the account that the real person now signs in to. The person can set a
/// new password with a reset code. An owner of the organisation keeps their password, because it is
/// the way in when the identity provider is down.
pub(crate) async fn remove_unconfirmed_access(
    db: &mut PgConnection,
    org_id: OrgId,
    account_id: AccountId,
    now: Timestamp,
) -> Result<Vec<SessionId>> {
    let is_owner: bool =
        sqlx::query_scalar("select exists(select from org_members where org_id = $1 and account_id = $2 and role = 'owner')")
            .bind(org_id)
            .bind(account_id)
            .fetch_one(&mut *db)
            .await?;
    if is_owner {
        return Ok(Vec::new());
    }
    sqlx::query(
        "update accounts
            set password_hash = null, totp_secret = null, totp_last_step = null,
                totp_pending_secret = null, totp_pending_expires_at = null
          where id = $1",
    )
    .bind(account_id)
    .execute(&mut *db)
    .await?;
    sqlx::query("delete from recovery_codes where account_id = $1").bind(account_id).execute(&mut *db).await?;
    sqlx::query("delete from two_factor_challenges where account_id = $1").bind(account_id).execute(&mut *db).await?;
    sqlx::query("update account_codes set used_at = $2 where account_id = $1 and used_at is null")
        .bind(account_id)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(&mut *db)
        .await?;
    Ok(sqlx::query_scalar("delete from sessions where account_id = $1 returning id").bind(account_id).fetch_all(db).await?)
}

/// Inserts a hashed single-use exchange code row into `sso_exchange_codes`.
async fn insert_exchange_code(
    db: &mut PgConnection,
    code_hash: &[u8; 32],
    account_id: AccountId,
    provider_id: SsoProviderId,
    app_challenge: &str,
    expires_at: Timestamp,
    now: Timestamp,
) -> Result<()> {
    sqlx::query(
        "insert into sso_exchange_codes (id, code_hash, account_id, provider_id, app_challenge, expires_at, created_at)
         values ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(Uuid::now_v7())
    .bind(&code_hash[..])
    .bind(account_id)
    .bind(provider_id)
    .bind(app_challenge)
    .bind(jiff_sqlx::Timestamp::from(expires_at))
    .bind(jiff_sqlx::Timestamp::from(now))
    .execute(db)
    .await?;
    Ok(())
}

/// Refuses SSO sign-in through `org_id` when `account_id` is deactivated by SCIM for `org_id`, or
/// has been deactivated by an admin (or has expired guest access) in `org_id` and holds no active
/// workspace membership in `org_id`.
async fn check_not_deactivated_in_org(db: &mut PgConnection, org_id: OrgId, account_id: AccountId, now: Timestamp) -> Result<()> {
    if scim::is_deactivated_in_org(db, org_id, account_id).await? {
        return Err(ApiError::forbidden("Your access to this organisation has ended. Ask an admin to reactivate you.").into());
    }
    let now_sql = jiff_sqlx::Timestamp::from(now);
    let (active_count, ended_count): (i64, i64) = sqlx::query_as(
        "select
             count(*) filter (
                 where m.deactivated_at is null
                   and (m.role <> 'guest' or m.guest_expires_at is null or m.guest_expires_at > $3)
             ),
             count(*) filter (
                 where (m.deactivated_at is not null and not m.left_voluntarily)
                    or (m.role = 'guest' and m.guest_expires_at is not null and m.guest_expires_at <= $3)
             )
           from members m
           join workspaces w on w.id = m.workspace_id
          where w.org_id = $1 and m.account_id = $2",
    )
    .bind(org_id)
    .bind(account_id)
    .bind(now_sql)
    .fetch_one(db)
    .await?;
    if active_count == 0 && ended_count > 0 {
        return Err(ApiError::forbidden("Your access to this organisation has ended. Ask an admin to reactivate you.").into());
    }
    Ok(())
}

/// Row locked during `auth.sso.finish` to verify the PKCE verifier and consume the one-time code.
#[derive(Debug, sqlx::FromRow)]
struct ExchangeCodeRow {
    /// Exchange code row ID.
    id: Uuid,
    /// Authenticated account ID.
    account_id: AccountId,
    /// Desktop app's PKCE S256 challenge.
    app_challenge: String,
    /// When the code expires.
    expires_at: jiff_sqlx::Timestamp,
    /// Set once traded for a session.
    used_at: Option<jiff_sqlx::Timestamp>,
}

/// Handles `auth.sso.finish`: verifies the desktop app's PKCE verifier against the single-use
/// exchange code and returns a new Rivet [`Session`] marked `auth_method = 'sso'`.
async fn finish(app: App, caller: Anyone, req: Finish) -> Result<Session> {
    app.limits.check(Bucket::SignInIp, &limits::ip_key(caller.ip)).await?;
    validate_pkce_verifier(req.code_verifier.expose())?;
    let expected_challenge = pkce_s256(req.code_verifier.expose());
    let code_hash = token_hash(req.code.expose());
    let now = app.now();
    let invalid = || ApiError::new(ErrorCode::Unauthenticated, "That sign-in code isn't valid or has expired. Sign in again.");

    let mut tx = app.db.begin().await?;
    let row: Option<ExchangeCodeRow> = sqlx::query_as(
        "select id, account_id, app_challenge, expires_at, used_at
           from sso_exchange_codes
          where code_hash = $1
          for update",
    )
    .bind(&code_hash[..])
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(invalid().into());
    };
    if row.used_at.is_some() || row.expires_at.to_jiff() <= now {
        return Err(invalid().into());
    }
    if row.app_challenge.len() != expected_challenge.len() || !bool::from(row.app_challenge.as_bytes().ct_eq(expected_challenge.as_bytes()))
    {
        return Err(invalid().into());
    }

    sqlx::query("update sso_exchange_codes set used_at = $2 where id = $1")
        .bind(row.id)
        .bind(jiff_sqlx::Timestamp::from(now))
        .execute(&mut *tx)
        .await?;
    let account = fetch_account(&mut *tx, row.account_id).await?;
    let session = insert_sso_session(&mut *tx, account, &caller.user_agent, now, app.timing.session_ttl).await?;
    tx.commit().await?;
    Ok(session)
}

/// Computes the RFC 7636 PKCE `S256` challenge (`BASE64URL_NO_PAD(SHA256(verifier))`).
fn pkce_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// Extracts the lowercase domain part of an email address.
pub(crate) fn email_domain(email: &str) -> Option<String> {
    let (_, domain) = email.rsplit_once('@')?;
    let trimmed = domain.trim().to_ascii_lowercase();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Derives a valid non-empty account display name (1 to 100 chars) from OIDC or SCIM claims or the email local part.
pub(crate) fn derive_account_name(display_name: Option<&str>, email: &str) -> String {
    let candidate =
        display_name.map(str::trim).filter(|s| !s.is_empty()).or_else(|| email.split_once('@').map(|(local, _)| local)).unwrap_or("User");
    let cleaned: String = candidate.chars().filter(|c| !c.is_control()).take(100).collect();
    if cleaned.trim().is_empty() { "User".into() } else { cleaned.trim().to_owned() }
}

/// Adds `duration` to `now`, clamping rather than panicking on out-of-range values.
fn add_duration(now: Timestamp, duration: Duration) -> Timestamp {
    let span = SignedDuration::try_from(duration).unwrap_or(SignedDuration::from_secs(60));
    now.checked_add(span).unwrap_or(now)
}

/// Generic user-facing error when an identity provider cannot be reached or returns malformed data.
fn provider_unreachable_error() -> ApiError {
    ApiError::new(ErrorCode::Internal, "Rivet couldn't reach your identity provider. Wait a moment and try again, or ask your admin.")
}

/// Generic user-facing error when an ID token fails signature or claim verification.
fn invalid_id_token_error() -> ApiError {
    ApiError::forbidden("Rivet couldn't verify the sign-in answer from your identity provider. Return to Rivet and try again.")
}

/// Extracts a safe human-readable sentence from a server [`Error`](crate::Error) without leaking internals.
fn error_sentence(err: &crate::Error) -> String {
    match err {
        crate::Error::Api(api) => api.message.clone(),
        crate::Error::Internal(_) => "Something went wrong while signing you in. Return to Rivet and try again.".into(),
    }
}

/// Builds the `303 See Other` loopback redirect carrying the one-time exchange code plus a plain
/// HTML fallback page telling the user to return to Rivet.
fn callback_success_response(redirect_uri: &str, code: &str) -> Response {
    let mut target = Url::parse(redirect_uri).expect("stored app_redirect_uri was validated on start");
    target.query_pairs_mut().append_pair("code", code);
    let body = render_callback_html("Sign-in complete", "You are signed in. You can close this tab and return to Rivet.");
    let mut response = (StatusCode::SEE_OTHER, body).into_response();
    apply_callback_security_headers(&mut response);
    if let Ok(location) = HeaderValue::from_str(target.as_str()) {
        response.headers_mut().insert(LOCATION, location);
    }
    response
}

/// Builds a plain HTML error page for failed `/auth/sso/callback` attempts.
fn callback_error_response(status: StatusCode, message: &str) -> Response {
    let body = render_callback_html("Sign-in failed", message);
    let mut response = (status, body).into_response();
    apply_callback_security_headers(&mut response);
    response
}

/// Renders a minimal, static, HTML-escaped plain page with no scripts or external resources.
fn render_callback_html(title: &str, message: &str) -> String {
    let title = escape_html(title);
    let message = escape_html(message);
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{title} — Rivet</title></head>\
         <body><h1>{title}</h1><p>{message}</p></body></html>"
    )
}

/// Escapes HTML special characters so no untrusted text can inject markup.
fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// Attaches strict anti-caching, framing, referrer, and CSP headers to every callback response.
fn apply_callback_security_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert("content-security-policy", HeaderValue::from_static("default-src 'none'; frame-ancestors 'none'"));
}
