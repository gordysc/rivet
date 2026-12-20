//! Fixed-window rate limits, shared through Redis when configured and kept in memory otherwise.
//!
//! Keys are SHA-256 hashes, so neither email addresses nor network addresses ever appear in Redis.
//! When Redis fails, checks fall back to local memory rather than locking everyone out.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ConnectInfo;
use axum::http::request::Parts;
use jiff::{SignedDuration, Timestamp};
use redis::Script;
use redis::aio::ConnectionManager;
use rivet_core::{ApiError, ErrorCode};
use sha2::{Digest as _, Sha256};
use tokio::time;

use crate::Result;
use crate::app::Clock;
use crate::config::Config;

/// Default per-address sign-in cap per 5-minute window, sized for a shared office network.
pub const DEFAULT_SIGN_IN_PER_IP: u32 = 600;
/// Default per-address sign-up cap per 1-hour window.
pub const DEFAULT_SIGN_UP_PER_IP: u32 = 200;
/// Default per-address cap for public mail-sending endpoints per 15-minute window.
pub const DEFAULT_MAIL_PER_IP: u32 = 200;
/// Default per-webhook request cap per 1-minute window.
pub const DEFAULT_WEBHOOK_PER_MINUTE: u32 = 60;
/// Default per-SCIM-token request cap per 1-minute window.
pub const DEFAULT_SCIM_PER_MINUTE: u32 = 300;
/// Default per-member slash command invocation cap per 1-minute window.
pub const DEFAULT_COMMAND_INVOKE_PER_MINUTE: u32 = 60;
/// Default per-member interactive block action cap per 1-minute window.
pub const DEFAULT_INTERACTION_ACT_PER_MINUTE: u32 = 120;
/// Default per-response-token request cap per 1-minute window.
pub const DEFAULT_APP_RESPONSE_PER_MINUTE: u32 = 60;

/// How long to wait on Redis before falling back to local memory.
const REDIS_TIMEOUT: Duration = Duration::from_secs(2);
/// When the in-memory table grows past this many entries, expired windows are swept periodically.
const SWEEP_AT: usize = 4096;
/// Minimum time between periodic sweeps so a flood of distinct keys cannot cause O(n^2) scans.
const SWEEP_INTERVAL: SignedDuration = SignedDuration::from_secs(10);
/// How many entries get a counter of their own. Past this, new keys share the counters in [`shared_slot`].
const MAX_LOCAL_ENTRIES: usize = 65_536;

/// Ensures the warning about an ignored `X-Forwarded-For` header is logged at most once per process.
static WARNED_UNTRUSTED_PROXY: AtomicBool = AtomicBool::new(false);

/// Atomic fixed-window increment: increments the counter, sets its TTL on the first hit (or if
/// missing), and returns `[count, remaining_ttl_ms]`.
const REDIS_WINDOW: &str = r"
local count = redis.call('INCR', KEYS[1])
if count == 1 then
    redis.call('PEXPIRE', KEYS[1], ARGV[1])
end
local ttl = redis.call('PTTL', KEYS[1])
if ttl < 0 then
    redis.call('PEXPIRE', KEYS[1], ARGV[1])
    ttl = tonumber(ARGV[1])
end
return {count, ttl}
";

/// One limit: at most `max` calls inside each `window`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    /// How many calls are allowed in one window.
    pub max: u32,
    /// How long each window lasts.
    pub window: Duration,
}

/// Every limit the server enforces. Tests can tighten these without sleeping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LimitRules {
    /// Password sign-in and two-factor verification, per client address (or IPv6 `/64`).
    pub sign_in_ip: Rule,
    /// Password sign-in, two-factor and password changes, per account or email.
    pub sign_in_account: Rule,
    /// New account sign-ups, per client address (or IPv6 `/64`).
    pub sign_up_ip: Rule,
    /// Creating and accepting workspace invites, per account.
    pub invite_account: Rule,
    /// Sending verification or password reset mail, per account or email.
    pub mail_account: Rule,
    /// Public requests that send mail, per client address (or IPv6 `/64`).
    pub mail_ip: Rule,
    /// Submitting email verification or password reset codes, per account or email.
    pub code_verify: Rule,
    /// Incoming webhook posts, per webhook ID.
    pub webhook: Rule,
    /// SCIM 2.0 provisioning requests, per SCIM token ID.
    pub scim_token: Rule,
    /// Slash command invocations, per workspace member.
    pub command_invoke: Rule,
    /// Interactive message actions and modal submissions, per workspace member.
    pub interaction_act: Rule,
    /// Delayed app response URL posts, per response token ID.
    pub app_response: Rule,
}

impl Default for LimitRules {
    fn default() -> Self {
        Self {
            sign_in_ip: Rule { max: DEFAULT_SIGN_IN_PER_IP, window: Duration::from_secs(5 * 60) },
            sign_in_account: Rule { max: 10, window: Duration::from_secs(5 * 60) },
            sign_up_ip: Rule { max: DEFAULT_SIGN_UP_PER_IP, window: Duration::from_secs(60 * 60) },
            invite_account: Rule { max: 20, window: Duration::from_secs(60 * 60) },
            mail_account: Rule { max: 5, window: Duration::from_secs(15 * 60) },
            mail_ip: Rule { max: DEFAULT_MAIL_PER_IP, window: Duration::from_secs(15 * 60) },
            code_verify: Rule { max: 10, window: Duration::from_secs(15 * 60) },
            webhook: Rule { max: DEFAULT_WEBHOOK_PER_MINUTE, window: Duration::from_secs(60) },
            scim_token: Rule { max: DEFAULT_SCIM_PER_MINUTE, window: Duration::from_secs(60) },
            command_invoke: Rule { max: DEFAULT_COMMAND_INVOKE_PER_MINUTE, window: Duration::from_secs(60) },
            interaction_act: Rule { max: DEFAULT_INTERACTION_ACT_PER_MINUTE, window: Duration::from_secs(60) },
            app_response: Rule { max: DEFAULT_APP_RESPONSE_PER_MINUTE, window: Duration::from_secs(60) },
        }
    }
}

impl LimitRules {
    /// Builds limit rules from server configuration, keeping the standard windows and per-account caps.
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        let mut rules = Self::default();
        rules.sign_in_ip.max = config.limit_sign_in_per_ip;
        rules.sign_up_ip.max = config.limit_sign_up_per_ip;
        rules.mail_ip.max = config.limit_mail_per_ip;
        rules
    }
}

/// What is being limited, paired with a caller key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Bucket {
    /// Password sign-in and two-factor steps, keyed by client IP (or IPv6 `/64`).
    SignInIp,
    /// Password sign-in, two-factor and password changes, keyed by email or account.
    SignInAccount,
    /// Account sign-ups, keyed by client IP (or IPv6 `/64`).
    SignUpIp,
    /// Creating or accepting invites, keyed by account.
    InviteAccount,
    /// Sending mail, keyed by account or email.
    MailAccount,
    /// Public mail-sending requests, keyed by client IP (or IPv6 `/64`).
    MailIp,
    /// Submitting a verification or reset code, keyed by account or email.
    CodeVerify,
    /// Incoming webhook calls, keyed by webhook ID.
    Webhook,
    /// SCIM 2.0 requests, keyed by SCIM token ID.
    ScimToken,
    /// Slash command invocations, keyed by member ID.
    CommandInvoke,
    /// Interactive block actions and modal submits, keyed by member ID.
    InteractionAct,
    /// Delayed response URL posts, keyed by response token ID.
    AppResponse,
}

impl Bucket {
    /// Stable identifier included in Redis keys and logs.
    fn name(self) -> &'static str {
        match self {
            Self::SignInIp => "sign_in_ip",
            Self::SignInAccount => "sign_in_account",
            Self::SignUpIp => "sign_up_ip",
            Self::InviteAccount => "invite_account",
            Self::MailAccount => "mail_account",
            Self::MailIp => "mail_ip",
            Self::CodeVerify => "code_verify",
            Self::Webhook => "webhook",
            Self::ScimToken => "scim_token",
            Self::CommandInvoke => "command_invoke",
            Self::InteractionAct => "interaction_act",
            Self::AppResponse => "app_response",
        }
    }

    /// Looks up the active [`Rule`] for this bucket.
    fn rule(self, rules: &LimitRules) -> Rule {
        match self {
            Self::SignInIp => rules.sign_in_ip,
            Self::SignInAccount => rules.sign_in_account,
            Self::SignUpIp => rules.sign_up_ip,
            Self::InviteAccount => rules.invite_account,
            Self::MailAccount => rules.mail_account,
            Self::MailIp => rules.mail_ip,
            Self::CodeVerify => rules.code_verify,
            Self::Webhook => rules.webhook,
            Self::ScimToken => rules.scim_token,
            Self::CommandInvoke => rules.command_invoke,
            Self::InteractionAct => rules.interaction_act,
            Self::AppResponse => rules.app_response,
        }
    }
}

/// Counter and reset time for one `(bucket, hashed_key)` entry in the in-memory fallback.
#[derive(Clone, Copy, Debug)]
struct Window {
    /// Hits recorded in the current window.
    count: u32,
    /// When the window expires and the counter resets to zero.
    resets_at: Timestamp,
}

/// In-memory rate-limit table guarded by a mutex.
#[derive(Debug)]
struct LocalState {
    /// Active fixed windows keyed by bucket and SHA-256 key hash.
    windows: HashMap<(Bucket, [u8; 32]), Window>,
    /// When expired entries were last swept, used to throttle scans under load.
    last_sweep: Timestamp,
}

/// Checks and records fixed-window limits. Clones are cheap and share the same state via `Arc`.
#[derive(Clone, Debug)]
pub struct Limiter {
    /// Shared Redis connection when configured; `None` runs purely in memory.
    redis: Option<ConnectionManager>,
    /// Key namespace in Redis (tests override this so repeated runs do not collide).
    prefix: String,
    /// In-memory fallback used without Redis or when Redis is unreachable.
    local: Arc<Mutex<LocalState>>,
    /// Clock used for local window expiry.
    clock: Clock,
    /// Caps and window lengths for each bucket.
    rules: LimitRules,
}

impl Limiter {
    /// A limiter backed by Redis when given, falling back to local memory otherwise.
    #[must_use]
    pub fn new(redis: Option<ConnectionManager>, clock: Clock, rules: LimitRules) -> Self {
        Self::with_prefix(redis, "rivet:limit", clock, rules)
    }

    /// A limiter using a custom Redis key prefix.
    #[must_use]
    pub fn with_prefix(redis: Option<ConnectionManager>, prefix: impl Into<String>, clock: Clock, rules: LimitRules) -> Self {
        let local = LocalState { windows: HashMap::new(), last_sweep: clock.now() };
        Self { redis, prefix: prefix.into(), local: Arc::new(Mutex::new(local)), clock, rules }
    }

    /// Counts one hit against `(bucket, key)` and refuses the call once the window is full.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorCode::RateLimited`] with how long to wait when the limit is exceeded.
    pub async fn check(&self, bucket: Bucket, key: &str) -> Result<()> {
        let rule = bucket.rule(&self.rules);
        let hashed = hash_key(bucket.name(), key);
        if let Some(redis) = &self.redis {
            // `ConnectionManager::clone` is a cheap handle to the same multiplexed connection.
            match self.check_redis(redis.clone(), bucket, &hashed, rule).await {
                Ok(outcome) => return outcome,
                Err(error) => {
                    // Never log `key`: it may be an email address or client IP.
                    tracing::warn!(%error, bucket = bucket.name(), "rate limit check on Redis failed; falling back to memory");
                }
            }
        }
        self.check_local(bucket, hashed, rule)
    }

    /// Runs the atomic fixed-window script in Redis with a bounded timeout.
    async fn check_redis(
        &self,
        mut conn: ConnectionManager,
        bucket: Bucket,
        hashed: &[u8; 32],
        rule: Rule,
    ) -> redis::RedisResult<Result<()>> {
        let redis_key = format!("{}:{}:{}", self.prefix, bucket.name(), hex(hashed));
        let window_ms = i64::try_from(rule.window.as_millis()).unwrap_or(i64::MAX).max(1);
        let script = Script::new(REDIS_WINDOW);
        let result = time::timeout(REDIS_TIMEOUT, script.key(redis_key).arg(window_ms).invoke_async::<(u32, i64)>(&mut conn)).await;
        let (count, ttl_ms) = match result {
            Ok(res) => res?,
            Err(_) => {
                return Err(redis::RedisError::from(std::io::Error::new(std::io::ErrorKind::TimedOut, "Redis rate limit check timed out")));
            }
        };
        if count > rule.max {
            let wait = Duration::from_millis(u64::try_from(ttl_ms.max(1)).unwrap_or(1));
            return Ok(Err(rate_limited(wait).into()));
        }
        Ok(Ok(()))
    }

    /// Enforces the fixed window in process memory; holds the mutex only briefly with no `.await`.
    fn check_local(&self, bucket: Bucket, hashed: [u8; 32], rule: Rule) -> Result<()> {
        let now = self.clock.now();
        let window_span = SignedDuration::try_from(rule.window).unwrap_or(SignedDuration::from_secs(60));
        // Standard-library `Mutex` is fine here because we never hold the guard across `.await`.
        let mut state = self.local.lock().expect("the rate limit lock is never poisoned");
        if state.windows.len() >= SWEEP_AT && now.duration_since(state.last_sweep) >= SWEEP_INTERVAL {
            state.windows.retain(|_, w| w.resets_at > now);
            state.last_sweep = now;
        }
        let key = (bucket, hashed);
        let slot = (bucket, shared_slot(&hashed));
        // A live counter is never dropped to make room, or a flood of new keys would lift the limits
        // already reached. A slot stays in use until its window ends, so its count isn't lost either.
        let share = !state.windows.contains_key(&key)
            && (state.windows.len() >= MAX_LOCAL_ENTRIES || state.windows.get(&slot).is_some_and(|w| w.resets_at > now));
        let key = if share { slot } else { key };
        let entry = state.windows.entry(key).or_insert(Window { count: 0, resets_at: now + window_span });
        if entry.resets_at <= now {
            entry.count = 0;
            entry.resets_at = now + window_span;
        }
        entry.count = entry.count.saturating_add(1);
        if entry.count > rule.max {
            let remaining_ms = entry.resets_at.duration_since(now).as_millis().max(1);
            let wait = Duration::from_millis(u64::try_from(remaining_ms).unwrap_or(1000));
            return Err(rate_limited(wait).into());
        }
        Ok(())
    }
}

/// Formats a client IP as a rate-limit key.
///
/// IPv4 addresses (including IPv4-mapped IPv6) are keyed individually. IPv6 addresses are keyed by
/// their `/64` prefix because one customer typically holds an entire `/64`.
#[must_use]
pub fn ip_key(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            format!("{}/64", Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
    }
}

/// The caller's network address, from the socket or from `X-Forwarded-For` when `trusted_proxies`
/// reverse proxies sit in front of the server.
///
/// With `trusted_proxies == 0`, `X-Forwarded-For` is ignored so callers cannot spoof their address,
/// and a one-time warning is logged if the header is seen. With `trusted_proxies == N`, the `N`-th
/// entry from the right is taken; fewer than `N` entries or an unreadable entry falls back to the
/// socket address.
#[must_use]
pub fn client_ip(parts: &Parts, trusted_proxies: usize) -> IpAddr {
    let peer = parts.extensions.get::<ConnectInfo<SocketAddr>>().map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |ci| ci.0.ip());
    resolve_ip(peer, &parts.headers, trusted_proxies, &WARNED_UNTRUSTED_PROXY).to_canonical()
}

/// Resolves the client IP given the socket peer address, HTTP headers, trusted proxy count, and a
/// one-shot flag for warning when `X-Forwarded-For` is ignored.
fn resolve_ip(peer: IpAddr, headers: &axum::http::HeaderMap, trusted_proxies: usize, warned: &AtomicBool) -> IpAddr {
    if trusted_proxies == 0 {
        if headers.contains_key("x-forwarded-for") && !warned.swap(true, Ordering::Relaxed) {
            // Never log the header value or peer IP: warn only that the proxy setting may be missing.
            tracing::warn!(
                "ignoring X-Forwarded-For because RIVET_TRUSTED_PROXIES is 0; set RIVET_TRUSTED_PROXIES when running behind a reverse proxy so callers don't share one rate limit"
            );
        }
        return peer;
    }
    let hops: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if hops.len() < trusted_proxies {
        return peer;
    }
    hops[hops.len() - trusted_proxies].parse::<IpAddr>().unwrap_or(peer)
}

/// Hashes a bucket and key together so the raw value never leaves this process.
fn hash_key(bucket: &str, key: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bucket.as_bytes());
    hasher.update([0]);
    hasher.update(key.as_bytes());
    hasher.finalize().into()
}

/// The counter that `hashed` shares with other keys when the in-memory table is full.
///
/// It keeps the first two bytes, so each bucket adds at most 65,536 shared counters. Keys that share
/// one can be refused early, but never late.
fn shared_slot(hashed: &[u8; 32]) -> [u8; 32] {
    let mut slot = [0; 32];
    slot[..2].copy_from_slice(&hashed[..2]);
    slot
}

/// Encodes bytes as lowercase hexadecimal for Redis keys.
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Builds a human-readable [`ErrorCode::RateLimited`] error telling the caller how long to wait.
fn rate_limited(wait: Duration) -> ApiError {
    let secs = wait.as_millis().div_ceil(1000).max(1);
    let message = if secs < 60 {
        format!("Too many tries. Wait {secs} {} and try again.", if secs == 1 { "second" } else { "seconds" })
    } else {
        let mins = secs.div_ceil(60);
        format!("Too many tries. Wait {mins} {} and try again.", if mins == 1 { "minute" } else { "minutes" })
    };
    ApiError::new(ErrorCode::RateLimited, message)
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use axum::http::HeaderMap;

    use super::*;

    /// In-memory `MakeWriter` that collects log lines emitted by a scoped tracing subscriber.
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

    /// Confirms `X-Forwarded-For` is ignored and logged once without any address when `trusted_proxies == 0`.
    #[test]
    fn forwarded_for_is_ignored_and_warns_once_without_trusted_proxies() {
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "198.51.100.7".parse().unwrap());
        let warned = AtomicBool::new(false);

        let buffer = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(buffer.clone()).finish();
        tracing::subscriber::with_default(subscriber, || {
            assert_eq!(resolve_ip(peer, &headers, 0, &warned), peer);
            assert_eq!(resolve_ip(peer, &headers, 0, &warned), peer);
        });

        let logged = String::from_utf8(buffer.0.lock().unwrap().clone()).unwrap();
        assert_eq!(logged.lines().count(), 1, "should warn once: {logged}");
        assert!(logged.contains("RIVET_TRUSTED_PROXIES"), "warning should name the setting: {logged}");
        assert!(!logged.contains("198.51.100.7"), "warning must not contain forwarded IP: {logged}");
        assert!(!logged.contains("127.0.0.1"), "warning must not contain peer IP: {logged}");
    }

    /// Confirms right-anchored selection ignores spoofed left entries and falls back on short/invalid lists.
    #[test]
    fn trusted_proxies_picks_from_the_right_and_ignores_spoofed_left_entries() {
        let peer: IpAddr = "10.0.0.2".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "spoofed, 203.0.113.9, 198.51.100.4, 10.0.0.1".parse().unwrap());
        let warned = AtomicBool::new(false);
        assert_eq!(resolve_ip(peer, &headers, 1, &warned), "10.0.0.1".parse::<IpAddr>().unwrap());
        assert_eq!(resolve_ip(peer, &headers, 2, &warned), "198.51.100.4".parse::<IpAddr>().unwrap());
        assert_eq!(resolve_ip(peer, &headers, 3, &warned), "203.0.113.9".parse::<IpAddr>().unwrap());
        // Spoofed non-IP at position 4 falls back to peer.
        assert_eq!(resolve_ip(peer, &headers, 4, &warned), peer);
        // Fewer hops than trusted proxies falls back to peer rather than trusting the leftmost value.
        assert_eq!(resolve_ip(peer, &headers, 5, &warned), peer);
        assert!(!warned.load(Ordering::Relaxed));
    }

    /// Confirms repeated `X-Forwarded-For` headers combine in arrival order.
    #[test]
    fn multiple_forwarded_for_headers_combine_in_order() {
        let peer: IpAddr = "10.0.0.2".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.append("x-forwarded-for", "203.0.113.1".parse().unwrap());
        headers.append("x-forwarded-for", "198.51.100.2, 10.0.0.1".parse().unwrap());
        let warned = AtomicBool::new(false);
        assert_eq!(resolve_ip(peer, &headers, 2, &warned), "198.51.100.2".parse::<IpAddr>().unwrap());
    }

    /// Confirms IPv4-mapped IPv6 maps to IPv4 and native IPv6 masks to a `/64` prefix.
    #[test]
    fn ip_key_normalizes_ipv4_mapped_and_masks_ipv6_to_slash_64() {
        let mapped = IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0xc633, 0x6401));
        assert_eq!(ip_key(mapped), "198.51.100.1");

        let first: IpAddr = "2001:db8:abcd:1::1".parse().unwrap();
        let second: IpAddr = "2001:db8:abcd:1:9999:8888:7777:6666".parse().unwrap();
        let other: IpAddr = "2001:db8:abcd:2::1".parse().unwrap();
        assert_eq!(ip_key(first), "2001:db8:abcd:1::/64");
        assert_eq!(ip_key(first), ip_key(second));
        assert_ne!(ip_key(first), ip_key(other));
    }

    /// Confirms the in-memory limiter refuses excess calls and resets once the clock passes the window.
    #[tokio::test]
    async fn local_limiter_resets_when_the_clock_advances() {
        let clock = Clock::default();
        let rules = LimitRules { sign_up_ip: Rule { max: 2, window: Duration::from_secs(60) }, ..LimitRules::default() };
        let limiter = Limiter::new(None, clock.clone(), rules);
        limiter.check(Bucket::SignUpIp, "198.51.100.1").await.unwrap();
        limiter.check(Bucket::SignUpIp, "198.51.100.1").await.unwrap();
        let err = limiter.check(Bucket::SignUpIp, "198.51.100.1").await.unwrap_err();
        assert!(matches!(err, crate::Error::Api(api) if api.code == ErrorCode::RateLimited && api.message.contains("minute")));

        clock.advance(Duration::from_secs(61));
        limiter.check(Bucket::SignUpIp, "198.51.100.1").await.unwrap();
    }

    /// Confirms a full table keeps the limits already reached, and still limits keys it has no room for.
    #[tokio::test]
    async fn a_full_local_table_keeps_its_limits() {
        let clock = Clock::default();
        let rules = LimitRules { sign_in_account: Rule { max: 1, window: Duration::from_secs(60) }, ..LimitRules::default() };
        let limiter = Limiter::new(None, clock.clone(), rules);
        limiter.check(Bucket::SignInAccount, "ada").await.unwrap();
        limiter.check(Bucket::SignInAccount, "ada").await.unwrap_err();

        {
            // Fill the table as a flood of other callers would, then let go of the lock.
            let mut state = limiter.local.lock().unwrap();
            let resets_at = clock.now() + SignedDuration::from_secs(60);
            for n in 0..MAX_LOCAL_ENTRIES {
                state.windows.insert((Bucket::MailAccount, hash_key("flood", &n.to_string())), Window { count: 1, resets_at });
            }
        }
        limiter.check(Bucket::SignInAccount, "bob").await.unwrap();
        limiter.check(Bucket::SignInAccount, "bob").await.unwrap_err();
        limiter.check(Bucket::SignInAccount, "ada").await.unwrap_err();

        // Room comes back, but Bob's window is still open in the shared counter.
        limiter.local.lock().unwrap().windows.retain(|(bucket, _), _| *bucket != Bucket::MailAccount);
        limiter.check(Bucket::SignInAccount, "bob").await.unwrap_err();
        clock.advance(Duration::from_secs(61));
        limiter.check(Bucket::SignInAccount, "bob").await.unwrap();
    }

    /// Confirms the hashed Redis key suffix never contains raw caller identifiers.
    #[test]
    fn redis_key_never_contains_raw_email_or_ip() {
        let hashed = hex(&hash_key(Bucket::SignInAccount.name(), "ada@example.com"));
        assert!(!hashed.contains("ada"));
        assert!(!hashed.contains("example.com"));
        assert_eq!(hashed.len(), 64);
    }

    /// Confirms a Redis command failure falls back to local memory rather than rejecting everyone.
    #[tokio::test]
    async fn broken_redis_falls_back_to_local_memory() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // A minimal mock Redis socket: lets ConnectionManager connect, then fails every script call.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    while let Ok(n) = socket.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let mut reply = Vec::new();
                        for cmd in req.split('*').skip(1) {
                            if cmd.contains("PING") {
                                reply.extend_from_slice(b"+PONG\r\n");
                            } else if cmd.contains("CLIENT") {
                                reply.extend_from_slice(b"+OK\r\n");
                            } else {
                                reply.extend_from_slice(b"-ERR simulated outage\r\n");
                            }
                        }
                        if socket.write_all(&reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let client = redis::Client::open(format!("redis://127.0.0.1:{port}")).unwrap();
        let config = redis::aio::ConnectionManagerConfig::new()
            .set_number_of_retries(0)
            .set_connection_timeout(Some(Duration::from_millis(200)))
            .set_response_timeout(Some(Duration::from_millis(200)));
        let manager = ConnectionManager::new_with_config(client, config).await.unwrap();
        let clock = Clock::default();
        let rules = LimitRules { sign_in_ip: Rule { max: 2, window: Duration::from_secs(60) }, ..LimitRules::default() };
        let limiter = Limiter::new(Some(manager), clock, rules);

        // Even though Redis fails, callers are not locked out and the local limit still applies.
        limiter.check(Bucket::SignInIp, "198.51.100.9").await.unwrap();
        limiter.check(Bucket::SignInIp, "198.51.100.9").await.unwrap();
        let err = limiter.check(Bucket::SignInIp, "198.51.100.9").await.unwrap_err();
        assert!(matches!(err, crate::Error::Api(api) if api.code == ErrorCode::RateLimited));
    }
}
