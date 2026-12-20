//! Load tool for opening many Rivet gateway connections and measuring message delivery latency.
//!
//! Refuses to target any non-loopback host unless `--allow-remote` is passed explicitly.

mod stats;

use std::io::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use clap::{Parser, ValueEnum};
use futures_util::{SinkExt as _, StreamExt as _};
use rivet_client::Api;
use rivet_core::account::{Secret, SignUp};
use rivet_core::event::{ClientFrame, Event, ServerFrame};
use rivet_core::message::Post;
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::workspace::{Boot, Create as CreateWorkspace};
use rivet_core::{ChannelId, EventSeq, WorkspaceId};
use tokio::sync::{Semaphore, watch};
use tokio::time::{self, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};
use url::{Host, Url};
use uuid::Uuid;

use crate::stats::{LatencyHistogram, Report};

/// Timeout for establishing one WebSocket connection and completing `Hello` -> `Ready`.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Interval between `ClientFrame::Ping` frames so connections stay alive during long runs.
const PING_INTERVAL: Duration = Duration::from_secs(25);

/// Maximum concurrent in-flight `messages.post` HTTP calls from the publisher loop.
const MAX_IN_FLIGHT_POSTS: usize = 64;

/// Output format for the load test summary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    /// Human-readable summary lines.
    #[default]
    Text,
    /// Machine-readable JSON object.
    Json,
    /// Human-readable summary followed by a blank line and the JSON object.
    Both,
}

/// Command-line options for `rivet-load`.
#[derive(Clone, Debug, Parser)]
#[command(name = "rivet-load", about = "Open N Rivet gateway connections, post messages, and measure delivery latency.")]
struct Args {
    /// Target Rivet server URL (must be loopback unless `--allow-remote` is set).
    #[arg(long, env = "RIVET_LOAD_SERVER", default_value = "http://127.0.0.1:7400")]
    server: Url,

    /// Allow running against a non-loopback server address.
    #[arg(long)]
    allow_remote: bool,

    /// Allow plain `http://` when `--allow-remote` is set (only use on a private test network).
    #[arg(long)]
    allow_insecure_http: bool,

    /// Number of concurrent `/gateway` WebSocket connections to open.
    #[arg(long, default_value_t = 100)]
    connections: usize,

    /// Target rate of `messages.post` calls per second during the measurement window.
    #[arg(long, default_value_t = 10.0)]
    rate: f64,

    /// Length of the timed posting window in seconds.
    #[arg(long, default_value_t = 30)]
    duration_secs: u64,

    /// Seconds to wait after opening connections before starting the timed posting window.
    #[arg(long, default_value_t = 2)]
    warmup_secs: u64,

    /// Extra seconds after posting ends to wait for remaining deliveries.
    #[arg(long, default_value_t = 5)]
    drain_secs: u64,

    /// Maximum simultaneous WebSocket handshakes while ramping up connections.
    #[arg(long, default_value_t = 256)]
    connect_concurrency: usize,

    /// Optional existing session token. Requires `--workspace` and `--channel`.
    #[arg(long, env = "RIVET_LOAD_TOKEN", value_parser = secret, hide_env_values = true)]
    token: Option<Secret>,

    /// Optional existing workspace ID. Requires `--token` and `--channel`.
    #[arg(long, env = "RIVET_LOAD_WORKSPACE")]
    workspace: Option<WorkspaceId>,

    /// Optional existing channel ID. Requires `--token` and `--workspace`.
    #[arg(long, env = "RIVET_LOAD_CHANNEL")]
    channel: Option<ChannelId>,

    /// Output format: `text`, `json`, or `both`.
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
}

/// Wraps a raw command-line or environment string in [`Secret`] so clap never prints it.
#[expect(clippy::unnecessary_wraps, reason = "clap value_parser requires a Result")]
fn secret(value: &str) -> Result<Secret, std::convert::Infallible> {
    Ok(Secret::new(value))
}

/// Resolved target credentials and channel for a load run.
struct Target {
    /// Authenticated API client configured with token and workspace.
    api: Api,
    /// Session token used to authenticate `/gateway` WebSocket handshakes.
    token: Secret,
    /// Target workspace ID.
    workspace: WorkspaceId,
    /// Target channel where load messages are posted.
    channel: ChannelId,
    /// Initial workspace event sequence so gateways subscribe from the current head.
    boot_seq: EventSeq,
}

/// Shared counters and latency recorder updated by all gateway tasks and the publisher loop.
struct RunState {
    /// Monotonic baseline timestamp for compact `u64` microsecond send-time storage.
    origin: Instant,
    /// Message text prefix (`rivet-load:<run_id>:`) isolating this run's messages from older traffic.
    prefix: String,
    /// Send timestamp (`micros_since_origin + 1`) indexed by message number; `0` means not yet sent.
    sent_at_us: Vec<AtomicU64>,
    /// Lock-free delivery latency histogram shared by all gateway reader tasks.
    latency: LatencyHistogram,
    /// Number of gateway sockets that completed `Hello` -> `Ready`.
    connections_opened: AtomicUsize,
    /// Number of gateway sockets that failed to connect or complete `Hello`.
    connect_errors: AtomicU64,
    /// Number of gateway sockets that disconnected or errored unexpectedly while running.
    gateway_errors: AtomicU64,
    /// Number of `messages.post` calls that succeeded.
    messages_posted: AtomicU64,
    /// Number of `messages.post` calls that failed.
    post_errors: AtomicU64,
}

impl RunState {
    /// Returns whole microseconds elapsed since `self.origin`.
    fn elapsed_us(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    /// Records the send timestamp for message `index` before posting it.
    fn mark_sent(&self, index: usize) {
        if let Some(slot) = self.sent_at_us.get(index) {
            // Store `elapsed + 1` so `0` unambiguously means "not yet sent".
            slot.store(self.elapsed_us().saturating_add(1), Ordering::Release);
        }
    }

    /// Records delivery latency if `text` belongs to this run and has a recorded send timestamp.
    fn observe_message(&self, text: &str) {
        let Some(rest) = text.strip_prefix(&self.prefix) else { return };
        let Ok(index) = rest.parse::<usize>() else { return };
        let Some(slot) = self.sent_at_us.get(index) else { return };
        let sent = slot.load(Ordering::Acquire);
        if sent == 0 {
            return;
        }
        let sent_us = sent - 1;
        let now_us = self.elapsed_us();
        self.latency.record_micros(now_us.saturating_sub(sent_us));
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    validate_args(&args)?;

    let api = build_api(&args)?;
    let target = prepare_target(&args, api).await?;
    let report = run_load(&args, target).await?;

    let mut stdout = std::io::stdout().lock();
    match args.format {
        OutputFormat::Text => writeln!(stdout, "{}", report.to_text())?,
        OutputFormat::Json => writeln!(stdout, "{}", report.to_json()?)?,
        OutputFormat::Both => {
            writeln!(stdout, "{}", report.to_text())?;
            writeln!(stdout, "{}", report.to_json()?)?;
        }
    }
    Ok(())
}

/// Checks CLI arguments and enforces the loopback safety guard before any network I/O.
///
/// # Errors
///
/// Returns an error if the target is non-loopback without `--allow-remote`, if numeric arguments
/// are out of range, or if partial credentials were supplied.
fn validate_args(args: &Args) -> anyhow::Result<()> {
    ensure_target_allowed(&args.server, args.allow_remote)?;
    if args.connections == 0 {
        bail!("Set --connections to at least 1.");
    }
    if !args.rate.is_finite() || args.rate <= 0.0 {
        bail!("Set --rate to a positive finite number of messages per second.");
    }
    if args.duration_secs == 0 {
        bail!("Set --duration-secs to at least 1.");
    }
    if args.connect_concurrency == 0 {
        bail!("Set --connect-concurrency to at least 1.");
    }
    let creds = [args.token.is_some(), args.workspace.is_some(), args.channel.is_some()];
    let given = creds.into_iter().filter(|&set| set).count();
    if given != 0 && given != 3 {
        bail!("Pass all three of --token, --workspace, and --channel together, or omit all three to create a temporary workspace.");
    }
    Ok(())
}

/// Refuses non-loopback targets unless `allow_remote` is explicitly `true`.
///
/// # Errors
///
/// Returns an error when `server` is not a loopback address and `allow_remote` is `false`.
fn ensure_target_allowed(server: &Url, allow_remote: bool) -> anyhow::Result<()> {
    if !allow_remote && !is_loopback(server) {
        bail!("Refusing to run load against a non-loopback address. Pass --allow-remote to target a remote server.");
    }
    Ok(())
}

/// Returns `true` when `url` points to `localhost`, `*.localhost`, `127.0.0.0/8`, or `::1`.
fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost") || host.to_ascii_lowercase().ends_with(".localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Constructs a [`rivet_client::Api`] respecting TLS safety rules.
///
/// # Errors
///
/// Returns an error if the URL is invalid or uses plain `http://` remotely without
/// `--allow-insecure-http`.
fn build_api(args: &Args) -> anyhow::Result<Api> {
    let api =
        if args.allow_remote && args.allow_insecure_http { Api::new_insecure(args.server.clone()) } else { Api::new(args.server.clone()) };
    api.context("couldn't configure the Rivet API client")
}

/// Uses caller-supplied credentials or creates a fresh load-test account and workspace.
///
/// # Errors
///
/// Returns an error if account sign-up, workspace creation, or `workspaces.boot` fails.
async fn prepare_target(args: &Args, api: Api) -> anyhow::Result<Target> {
    if let (Some(token), Some(workspace), Some(channel)) = (args.token.clone(), args.workspace, args.channel) {
        let authed = api.with_token(token.clone()).with_workspace(workspace);
        let boot = authed.call(Boot {}).await.map_err(|e| anyhow::anyhow!("workspaces.boot failed: {}", e.message))?;
        return Ok(Target { api: authed, token, workspace, channel, boot_seq: boot.seq });
    }

    let suffix = Uuid::now_v7().simple().to_string();
    let email = format!("load-{suffix}@example.com");
    let password = Secret::new(format!("load-pass-{suffix}"));
    let session = api
        .call(SignUp { email, name: "Load Runner".into(), password })
        .await
        .map_err(|e| anyhow::anyhow!("accounts.signUp failed: {}", e.message))?;
    let authed = api.with_token(session.token.clone());
    let created = authed
        .call(CreateWorkspace { name: format!("Load {suffix}"), org_id: None })
        .await
        .map_err(|e| anyhow::anyhow!("workspaces.create failed: {}", e.message))?;
    let workspace = created.workspace.id;
    let in_workspace = authed.with_workspace(workspace);
    let boot = in_workspace.call(Boot {}).await.map_err(|e| anyhow::anyhow!("workspaces.boot failed: {}", e.message))?;
    let channel = boot
        .channels
        .into_iter()
        .find(|entry| entry.channel.name == "general")
        .map(|entry| entry.channel.id)
        .context("newly created workspace did not contain a #general channel")?;
    Ok(Target { api: in_workspace, token: session.token, workspace, channel, boot_seq: boot.seq })
}

/// Opens `args.connections` gateways, posts at `args.rate` for `args.duration_secs`, and summarizes.
///
/// # Errors
///
/// Returns an error if building the gateway WebSocket URL fails.
async fn run_load(args: &Args, target: Target) -> anyhow::Result<Report> {
    let ws_url = gateway_url(&args.server)?;
    let expected_posts = ((args.rate * (args.duration_secs as f64)).ceil() as usize).saturating_add(128);
    let run_id = Uuid::now_v7().simple().to_string();
    let state = Arc::new(RunState {
        origin: Instant::now(),
        prefix: format!("rivet-load:{run_id}:"),
        sent_at_us: (0..expected_posts).map(|_| AtomicU64::new(0)).collect(),
        latency: LatencyHistogram::new(),
        connections_opened: AtomicUsize::new(0),
        connect_errors: AtomicU64::new(0),
        gateway_errors: AtomicU64::new(0),
        messages_posted: AtomicU64::new(0),
        post_errors: AtomicU64::new(0),
    });

    let (stop_tx, stop_rx) = watch::channel(false);
    let connect_slots = Arc::new(Semaphore::new(args.connect_concurrency));
    let mut ready_waiters = Vec::with_capacity(args.connections);
    let mut tasks = Vec::with_capacity(args.connections);

    for _ in 0..args.connections {
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        ready_waiters.push(ready_rx);
        let ws_url = ws_url.clone();
        let token = target.token.clone();
        let workspace = target.workspace;
        let boot_seq = target.boot_seq;
        let state = Arc::clone(&state);
        let connect_slots = Arc::clone(&connect_slots);
        let stop_rx = stop_rx.clone();
        tasks.push(tokio::spawn(async move {
            run_gateway(ws_url, token, workspace, boot_seq, connect_slots, state, ready_tx, stop_rx).await;
        }));
    }

    for waiter in ready_waiters {
        let _ = waiter.await;
    }

    let opened = state.connections_opened.load(Ordering::Acquire);
    if args.warmup_secs > 0 {
        time::sleep(Duration::from_secs(args.warmup_secs)).await;
    }

    // Pace message posts at `args.rate` messages/sec across `args.duration_secs`.
    let period = Duration::from_secs_f64((1.0 / args.rate).max(1e-6));
    let mut ticker = time::interval(period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Burst);
    let post_slots = Arc::new(Semaphore::new(MAX_IN_FLIGHT_POSTS));
    let post_started = Instant::now();
    let window = Duration::from_secs(args.duration_secs);
    let mut post_tasks = Vec::new();
    let mut msg_index: usize = 0;

    while post_started.elapsed() < window && msg_index < state.sent_at_us.len() {
        ticker.tick().await;
        if post_started.elapsed() >= window {
            break;
        }
        let Ok(permit) = Arc::clone(&post_slots).acquire_owned().await else { break };
        let api = target.api.clone();
        let channel = target.channel;
        let state = Arc::clone(&state);
        let idx = msg_index;
        msg_index += 1;
        post_tasks.push(tokio::spawn(async move {
            let _permit = permit;
            let text = format!("{}{idx}", state.prefix);
            state.mark_sent(idx);
            let req = Post {
                channel,
                text,
                thread: None,
                broadcast: false,
                nonce: Uuid::new_v4(),
                files: Vec::new(),
                kind: Default::default(),
                blocks: Vec::new(),
            };
            match api.call(req).await {
                Ok(_) => {
                    state.messages_posted.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    state.post_errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    for task in post_tasks {
        let _ = task.await;
    }
    let elapsed_secs = post_started.elapsed().as_secs_f64().max(1e-6);

    let messages_posted = state.messages_posted.load(Ordering::Acquire);
    let deliveries_expected = messages_posted.saturating_mul(u64::try_from(opened).unwrap_or(0));

    // Wait briefly for in-flight deliveries to arrive on all open gateway sockets.
    let drain_deadline = Instant::now() + Duration::from_secs(args.drain_secs);
    while Instant::now() < drain_deadline && state.latency.count() < deliveries_expected {
        time::sleep(Duration::from_millis(25)).await;
    }

    // Signal every gateway task to close cleanly and wait briefly for tasks to unwind.
    let _ = stop_tx.send(true);
    let _ = time::timeout(Duration::from_secs(5), async {
        for task in tasks {
            let _ = task.await;
        }
    })
    .await;

    let connect_errors = state.connect_errors.load(Ordering::Acquire);
    let post_errors = state.post_errors.load(Ordering::Acquire);
    let gateway_errors = state.gateway_errors.load(Ordering::Acquire);
    let deliveries_received = state.latency.count();

    Ok(Report {
        server: target.api.server().as_str().to_owned(),
        connections_requested: args.connections,
        connections_opened: opened,
        connect_errors,
        duration_secs: elapsed_secs,
        messages_posted,
        post_errors,
        messages_per_sec: (messages_posted as f64) / elapsed_secs,
        deliveries_expected,
        deliveries_received,
        deliveries_per_sec: (deliveries_received as f64) / elapsed_secs,
        gateway_errors,
        errors_total: connect_errors.saturating_add(post_errors).saturating_add(gateway_errors),
        delivery_latency: state.latency.summary(),
    })
}

/// Drives one WebSocket gateway connection from handshake until shutdown.
#[expect(clippy::too_many_arguments, reason = "spawned connection task owns its handles directly")]
async fn run_gateway(
    ws_url: String,
    token: Secret,
    workspace: WorkspaceId,
    boot_seq: EventSeq,
    connect_slots: Arc<Semaphore>,
    state: Arc<RunState>,
    ready_tx: tokio::sync::oneshot::Sender<()>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let permit = match connect_slots.acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => {
            state.connect_errors.fetch_add(1, Ordering::Relaxed);
            let _ = ready_tx.send(());
            return;
        }
    };

    let Ok(mut request) = ws_url.into_client_request() else {
        state.connect_errors.fetch_add(1, Ordering::Relaxed);
        let _ = ready_tx.send(());
        return;
    };
    let Ok(auth) = HeaderValue::from_str(&format!("Bearer {}", token.expose())) else {
        state.connect_errors.fetch_add(1, Ordering::Relaxed);
        let _ = ready_tx.send(());
        return;
    };
    let Ok(ws_header) = HeaderValue::from_str(&workspace.to_string()) else {
        state.connect_errors.fetch_add(1, Ordering::Relaxed);
        let _ = ready_tx.send(());
        return;
    };
    request.headers_mut().insert(AUTHORIZATION, auth);
    request.headers_mut().insert(WORKSPACE_HEADER, ws_header);

    let mut socket = match time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request)).await {
        Ok(Ok((socket, _))) => socket,
        _ => {
            state.connect_errors.fetch_add(1, Ordering::Relaxed);
            let _ = ready_tx.send(());
            return;
        }
    };

    let Ok(hello) = serde_json::to_string(&ClientFrame::Hello { seq: boot_seq }) else {
        state.connect_errors.fetch_add(1, Ordering::Relaxed);
        let _ = ready_tx.send(());
        return;
    };
    if !matches!(time::timeout(CONNECT_TIMEOUT, socket.send(Frame::text(hello))).await, Ok(Ok(()))) {
        state.connect_errors.fetch_add(1, Ordering::Relaxed);
        let _ = ready_tx.send(());
        return;
    }

    // Wait for `ServerFrame::Ready` before releasing the handshake semaphore permit.
    let handshake = time::timeout(CONNECT_TIMEOUT, async {
        while let Some(Ok(frame)) = socket.next().await {
            if let Frame::Text(text) = frame
                && let Ok(parsed) = serde_json::from_str::<ServerFrame>(&text)
            {
                match parsed {
                    ServerFrame::Ready { .. } => return true,
                    ServerFrame::Event { .. } | ServerFrame::Signal { .. } | ServerFrame::Pong => {}
                    ServerFrame::Reload | ServerFrame::Closing { .. } => return false,
                }
            }
        }
        false
    })
    .await;

    drop(permit);
    if !matches!(handshake, Ok(true)) {
        state.connect_errors.fetch_add(1, Ordering::Relaxed);
        let _ = ready_tx.send(());
        return;
    }

    state.connections_opened.fetch_add(1, Ordering::AcqRel);
    let _ = ready_tx.send(());

    let mut ping_tick = time::interval(PING_INTERVAL);
    ping_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    ping_tick.tick().await;
    let ping_payload = serde_json::to_string(&ClientFrame::Ping).unwrap_or_else(|_| r#"{"type":"ping"}"#.to_owned());

    loop {
        tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    let _ = time::timeout(Duration::from_secs(1), socket.send(Frame::Close(None))).await;
                    return;
                }
            }
            _ = ping_tick.tick() => {
                if socket.send(Frame::text(ping_payload.clone())).await.is_err() {
                    state.gateway_errors.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
            incoming = socket.next() => match incoming {
                Some(Ok(Frame::Text(text))) => {
                    if let Ok(frame) = serde_json::from_str::<ServerFrame>(&text) {
                        match frame {
                            ServerFrame::Event { event: Event::MessagePosted { message, .. }, .. } => {
                                state.observe_message(&message.text);
                            }
                            ServerFrame::Event { .. }
                            | ServerFrame::Signal { .. }
                            | ServerFrame::Ready { .. }
                            | ServerFrame::Pong => {}
                            ServerFrame::Reload | ServerFrame::Closing { .. } => {
                                if !*stop_rx.borrow() {
                                    state.gateway_errors.fetch_add(1, Ordering::Relaxed);
                                }
                                return;
                            }
                        }
                    }
                }
                Some(Ok(Frame::Ping(data))) => {
                    if socket.send(Frame::Pong(data)).await.is_err() {
                        state.gateway_errors.fetch_add(1, Ordering::Relaxed);
                        return;
                    }
                }
                Some(Ok(Frame::Pong(_))) => {}
                Some(Ok(Frame::Close(_))) | None => {
                    if !*stop_rx.borrow() {
                        state.gateway_errors.fetch_add(1, Ordering::Relaxed);
                    }
                    return;
                }
                Some(Ok(Frame::Binary(_) | Frame::Frame(_))) | Some(Err(_)) => {
                    state.gateway_errors.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            }
        }
    }
}

/// Converts a server HTTP(S) base URL into the corresponding `/gateway` WebSocket URL.
///
/// # Errors
///
/// Returns an error if the scheme cannot be switched to `ws` or `wss`.
fn gateway_url(server: &Url) -> anyhow::Result<String> {
    let mut url = server.clone();
    if let Ok(mut segments) = url.path_segments_mut() {
        segments.pop_if_empty();
        segments.push("gateway");
    }
    let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
    url.set_scheme(scheme).map_err(|()| anyhow::anyhow!("couldn't build a WebSocket address from {server}"))?;
    Ok(url.into())
}

#[cfg(test)]
mod tests {
    //! Unit tests for loopback safety checks and CLI validation.

    use super::*;

    /// Verifies non-loopback targets are refused unless `--allow-remote` is set.
    #[test]
    fn refuses_non_loopback_without_allow_remote_flag() {
        for local in ["http://127.0.0.1:7400", "http://localhost:7400", "http://test.localhost:7400", "http://[::1]:7400"] {
            let url = Url::parse(local).unwrap();
            assert!(ensure_target_allowed(&url, false).is_ok(), "{local} should be allowed");
        }
        for remote in ["https://chat.example.com", "http://10.0.0.5:7400", "https://192.168.1.20"] {
            let url = Url::parse(remote).unwrap();
            assert!(ensure_target_allowed(&url, false).is_err(), "{remote} should be refused without --allow-remote");
            assert!(ensure_target_allowed(&url, true).is_ok(), "{remote} should be allowed with --allow-remote");
        }
    }

    /// Verifies CLI argument parsing rejects partial credential flags.
    #[test]
    fn rejects_partial_credentials() {
        let parsed = Args::try_parse_from(["rivet-load", "--token", "rvs_example"]).unwrap();
        assert!(validate_args(&parsed).is_err());
    }
}
