//! The live WebSocket connection to a workspace's event log.
//!
//! [`connect`] spawns a background task that opens `/gateway`, resumes from the last sequence
//! number it delivered, pings on a fixed schedule, and reconnects with growing, jittered waits if
//! the connection drops. Dropping [`GatewayHandle`] closes the connection and stops retries.

use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use rivet_core::event::{ClientFrame, ServerFrame, Signal};
use rivet_core::method::WORKSPACE_HEADER;
use rivet_core::{ApiError, ErrorCode, Event, EventSeq, MemberId};
use tokio::sync::mpsc;
use tokio::time::{self, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};
use tokio_tungstenite::tungstenite::{self, Message as Frame};

use crate::api::Api;

/// Capacity of the update channel delivered to the app.
const UPDATE_BUFFER: usize = 256;
/// Capacity of the non-blocking outbound frame channel.
const OUTBOUND_BUFFER: usize = 64;
/// Shortest wait before reconnecting.
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
/// Longest wait before reconnecting.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How long a connection must stay online before its retry wait resets to [`INITIAL_BACKOFF`].
const STABLE_AFTER: Duration = Duration::from_secs(15);
/// How often to send a [`ClientFrame::Ping`] regardless of incoming traffic, so the server's
/// 90-second client-inactivity check never closes a read-only connection.
const PING_INTERVAL: Duration = Duration::from_secs(25);
/// How long to wait for [`ServerFrame::Pong`] before treating the connection as lost.
const PONG_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the WebSocket upgrade and `Hello` handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long to wait when writing a live frame to the WebSocket.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for a clean close frame when shutting down.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Something the gateway has to tell the app.
#[derive(Clone, Debug, PartialEq)]
#[expect(clippy::large_enum_variant, reason = "nearly every update is an event")]
pub enum Update {
    /// Opening a connection and catching up.
    Connecting,
    /// Caught up and listening for live events.
    Online {
        /// Who's active in the workspace right now.
        active: Vec<MemberId>,
    },
    /// A durable event in the workspace's log.
    Event {
        /// Its position in the log.
        seq: EventSeq,
        /// What changed.
        event: Event,
    },
    /// Something transient, such as typing or presence.
    Signal(Signal),
    /// Too much was missed to catch up one event at a time. Call `workspaces.boot` and reconnect.
    Reload,
    /// The connection dropped and will be tried again after `retry_in`.
    Offline {
        /// How long until the next connection attempt.
        retry_in: Duration,
    },
    /// The session ended or the member was removed. The gateway has stopped retrying.
    SignedOut(ApiError),
}

/// Controls a running gateway task. Dropping it closes the connection and stops retries.
#[derive(Debug)]
pub struct GatewayHandle {
    /// Bounded sender into the gateway task. Dropping it closes the channel and stops the task.
    outbound: mpsc::Sender<ClientFrame>,
}

impl GatewayHandle {
    /// Queues a frame to send to the gateway. Never blocks: if the connection is offline or the
    /// queue is full, the frame is dropped.
    pub fn send(&self, frame: ClientFrame) {
        let _ = self.outbound.try_send(frame);
    }
}

/// Timings for the gateway loop, separated so tests can exercise timeouts quickly.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Timings {
    /// Shortest wait before the first reconnect attempt.
    pub initial_backoff: Duration,
    /// Upper bound on the wait between reconnect attempts.
    pub max_backoff: Duration,
    /// How long a session must stay online before reconnect backoff resets.
    pub stable_after: Duration,
    /// How often to send a [`ClientFrame::Ping`] regardless of incoming traffic.
    pub ping_interval: Duration,
    /// How long to wait for [`ServerFrame::Pong`] before treating the socket as dead.
    pub pong_timeout: Duration,
    /// Timeout for the WebSocket upgrade and initial `Hello` handshake.
    pub handshake_timeout: Duration,
    /// Timeout for writing an individual live frame to the socket.
    pub send_timeout: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            initial_backoff: INITIAL_BACKOFF,
            max_backoff: MAX_BACKOFF,
            stable_after: STABLE_AFTER,
            ping_interval: PING_INTERVAL,
            pong_timeout: PONG_TIMEOUT,
            handshake_timeout: HANDSHAKE_TIMEOUT,
            send_timeout: SEND_TIMEOUT,
        }
    }
}

/// Connects to the gateway on the current tokio runtime, resuming from `from`.
///
/// The returned receiver yields [`Update`]s until [`GatewayHandle`] is dropped, the server asks
/// for a [`Update::Reload`], or the session ends ([`Update::SignedOut`]).
///
/// # Panics
///
/// When called outside a tokio runtime.
#[must_use]
pub fn connect(api: Api, from: EventSeq) -> (GatewayHandle, mpsc::Receiver<Update>) {
    connect_with_timings(api, from, Timings::default())
}

/// Spawns the gateway task using custom `timings`, resuming from `from`.
///
/// Tests use this entry point to run short timeouts without waiting seconds.
pub(crate) fn connect_with_timings(api: Api, from: EventSeq, timings: Timings) -> (GatewayHandle, mpsc::Receiver<Update>) {
    let (updates_tx, updates_rx) = mpsc::channel(UPDATE_BUFFER);
    let (outbound_tx, outbound_rx) = mpsc::channel(OUTBOUND_BUFFER);
    // `tokio::spawn` requires a `Send + 'static` future so the runtime can move it across threads,
    // so `run` takes ownership of `api` and both channel ends by value.
    tokio::spawn(run(api, from, timings, outbound_rx, updates_tx));
    (GatewayHandle { outbound: outbound_tx }, updates_rx)
}

/// Why a single WebSocket attempt ended.
enum AttemptEnd {
    /// The caller dropped the handle or update receiver.
    Stopped,
    /// The server asked the client to boot afresh.
    Reload,
    /// The session ended or the member is no longer in the workspace.
    SignedOut(ApiError),
    /// A network, protocol, or transient server failure.
    Lost {
        /// When the connection reached [`ServerFrame::Ready`], if it did.
        online_since: Option<Instant>,
    },
}

/// Runs the reconnect loop until stopped, asked to reload, or signed out.
///
/// Updates `last_seq` as events are delivered so each reconnect resumes where the last stopped.
async fn run(api: Api, mut last_seq: EventSeq, timings: Timings, mut outbound: mpsc::Receiver<ClientFrame>, updates: mpsc::Sender<Update>) {
    // Check credentials before entering the retry loop.
    if api.token().is_none() {
        let _ = deliver(&updates, &mut outbound, Update::SignedOut(ApiError::new(ErrorCode::Unauthenticated, "Sign in first."))).await;
        return;
    }
    if api.workspace().is_none() {
        let _ = deliver(&updates, &mut outbound, Update::SignedOut(ApiError::invalid("Choose a workspace first."))).await;
        return;
    }

    let mut attempt: u32 = 0;
    loop {
        // `deliver` returns `false` when the receiver or handle is dropped, meaning the app shut down.
        if !deliver(&updates, &mut outbound, Update::Connecting).await {
            return;
        }
        match run_once(&api, &mut last_seq, timings, &mut outbound, &updates).await {
            AttemptEnd::Stopped => return,
            AttemptEnd::Reload => {
                let _ = deliver(&updates, &mut outbound, Update::Reload).await;
                return;
            }
            AttemptEnd::SignedOut(error) => {
                let _ = deliver(&updates, &mut outbound, Update::SignedOut(error)).await;
                return;
            }
            AttemptEnd::Lost { online_since } => {
                if online_since.is_some_and(|since| since.elapsed() >= timings.stable_after) {
                    attempt = 0;
                }
                let retry_in = backoff_delay(attempt, timings.initial_backoff, timings.max_backoff);
                // `saturating_add` clamps at `u32::MAX` instead of wrapping during long outages.
                attempt = attempt.saturating_add(1);
                tracing::debug!("gateway reconnect");
                if !deliver(&updates, &mut outbound, Update::Offline { retry_in }).await {
                    return;
                }
                if !wait_or_closed(retry_in, &mut outbound, &updates).await {
                    return;
                }
            }
        }
    }
}

/// Drives one WebSocket connection from handshake until disconnect, reload, or shutdown.
///
/// Advances `last_seq` only after delivering each event to `updates` so reconnects never skip one.
async fn run_once(
    api: &Api,
    last_seq: &mut EventSeq,
    timings: Timings,
    outbound: &mut mpsc::Receiver<ClientFrame>,
    updates: &mpsc::Sender<Update>,
) -> AttemptEnd {
    let request = match build_request(api) {
        Ok(req) => req,
        Err(error) => return AttemptEnd::SignedOut(error),
    };

    let connect_fut = time::timeout(timings.handshake_timeout, tokio_tungstenite::connect_async(request));
    // `tokio::select!` races the branches and cancels the rest as soon as one finishes.
    let mut socket = tokio::select! {
        res = connect_fut => match res {
            Ok(Ok((socket, _))) => socket,
            Ok(Err(error)) => {
                if let Some(auth_error) = signed_out_from_connect_error(&error) {
                    return AttemptEnd::SignedOut(auth_error);
                }
                tracing::debug!(%error, "gateway connect failed");
                return AttemptEnd::Lost { online_since: None };
            }
            Err(_) => {
                tracing::debug!("gateway connect timed out");
                return AttemptEnd::Lost { online_since: None };
            }
        },
        () = updates.closed() => return AttemptEnd::Stopped,
        () = wait_outbound_closed(outbound) => return AttemptEnd::Stopped,
    };

    let hello = match encode_frame(&ClientFrame::Hello { seq: *last_seq }) {
        Ok(frame) => frame,
        Err(_) => return AttemptEnd::Lost { online_since: None },
    };
    match send_or_stop(&mut socket, hello, timings.handshake_timeout, outbound, updates).await {
        SendResult::Sent => {}
        SendResult::Stopped => {
            close_quietly(&mut socket).await;
            return AttemptEnd::Stopped;
        }
        SendResult::Failed => return AttemptEnd::Lost { online_since: None },
    }

    // Drain any transient frames queued while offline before forwarding live ones, stopping if the
    // handle was already dropped.
    loop {
        match outbound.try_recv() {
            Ok(_) => {}
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                close_quietly(&mut socket).await;
                return AttemptEnd::Stopped;
            }
        }
    }

    let mut online_since: Option<Instant> = None;
    let mut next_ping = Instant::now() + timings.ping_interval;
    let mut awaiting_pong: Option<Instant> = None;

    loop {
        let deadline = match awaiting_pong {
            Some(sent_at) => sent_at + timings.pong_timeout,
            None => next_ping,
        };
        let keepalive = time::sleep_until(deadline);
        // `Sleep` cannot move once polled (`!Unpin`); pinning it on the stack lets `select!` poll `&mut keepalive`.
        tokio::pin!(keepalive);

        tokio::select! {
            () = updates.closed() => {
                close_quietly(&mut socket).await;
                return AttemptEnd::Stopped;
            }
            outbound_frame = outbound.recv() => match outbound_frame {
                None => {
                    close_quietly(&mut socket).await;
                    return AttemptEnd::Stopped;
                }
                Some(ClientFrame::Hello { .. }) => {
                    // The gateway already sent Hello for this connection.
                }
                Some(frame) => {
                    if let Ok(encoded) = encode_frame(&frame) {
                        match send_or_stop(&mut socket, encoded, timings.send_timeout, outbound, updates).await {
                            SendResult::Sent => {}
                            SendResult::Stopped => {
                                close_quietly(&mut socket).await;
                                return AttemptEnd::Stopped;
                            }
                            SendResult::Failed => return AttemptEnd::Lost { online_since },
                        }
                    }
                }
            },
            () = &mut keepalive => {
                if awaiting_pong.is_some() {
                    tracing::debug!("gateway pong timed out");
                    close_quietly(&mut socket).await;
                    return AttemptEnd::Lost { online_since };
                }
                // `let ... else` binds `ping` in this scope and returns early if encoding fails.
                let Ok(ping) = encode_frame(&ClientFrame::Ping) else {
                    return AttemptEnd::Lost { online_since };
                };
                match send_or_stop(&mut socket, ping, timings.send_timeout, outbound, updates).await {
                    SendResult::Sent => awaiting_pong = Some(Instant::now()),
                    SendResult::Stopped => {
                        close_quietly(&mut socket).await;
                        return AttemptEnd::Stopped;
                    }
                    SendResult::Failed => return AttemptEnd::Lost { online_since },
                }
            }
            incoming = socket.next() => match incoming {
                Some(Ok(Frame::Text(text))) => {
                    let Ok(frame) = serde_json::from_str::<ServerFrame>(&text) else {
                        tracing::warn!("gateway received an unreadable frame");
                        close_quietly(&mut socket).await;
                        return AttemptEnd::Lost { online_since };
                    };
                    match frame {
                        ServerFrame::Ready { seq, active } => {
                            if seq > *last_seq {
                                *last_seq = seq;
                            }
                            if online_since.is_none() {
                                online_since = Some(Instant::now());
                            }
                            if !deliver(updates, outbound, Update::Online { active }).await {
                                close_quietly(&mut socket).await;
                                return AttemptEnd::Stopped;
                            }
                        }
                        ServerFrame::Event { seq, event } => {
                            if !deliver(updates, outbound, Update::Event { seq, event }).await {
                                close_quietly(&mut socket).await;
                                return AttemptEnd::Stopped;
                            }
                            if seq > *last_seq {
                                *last_seq = seq;
                            }
                        }
                        ServerFrame::Signal { signal } => {
                            if !deliver(updates, outbound, Update::Signal(signal)).await {
                                close_quietly(&mut socket).await;
                                return AttemptEnd::Stopped;
                            }
                        }
                        ServerFrame::Reload => {
                            close_quietly(&mut socket).await;
                            return AttemptEnd::Reload;
                        }
                        ServerFrame::Pong => {
                            if let Some(sent) = awaiting_pong.take() {
                                tracing::debug!(elapsed_us = sent.elapsed().as_micros() as u64, "gateway round trip");
                            }
                            next_ping = Instant::now() + timings.ping_interval;
                        }
                        ServerFrame::Closing { error } => {
                            close_quietly(&mut socket).await;
                            if is_terminal_auth_error(error.code) {
                                return AttemptEnd::SignedOut(error);
                            }
                            return AttemptEnd::Lost { online_since };
                        }
                    }
                }
                Some(Ok(Frame::Ping(payload))) => {
                    match send_or_stop(&mut socket, Frame::Pong(payload), timings.send_timeout, outbound, updates).await {
                        SendResult::Sent => {}
                        SendResult::Stopped => {
                            close_quietly(&mut socket).await;
                            return AttemptEnd::Stopped;
                        }
                        SendResult::Failed => return AttemptEnd::Lost { online_since },
                    }
                }
                Some(Ok(Frame::Pong(_))) => {}
                Some(Ok(Frame::Close(_))) | None => {
                    return AttemptEnd::Lost { online_since };
                }
                Some(Ok(Frame::Binary(_) | Frame::Frame(_))) => {
                    close_quietly(&mut socket).await;
                    return AttemptEnd::Lost { online_since };
                }
                Some(Err(error)) => {
                    tracing::debug!(%error, "gateway read failed");
                    return AttemptEnd::Lost { online_since };
                }
            }
        }
    }
}

/// Outcome of writing a single WebSocket frame while watching for shutdown.
enum SendResult {
    /// The frame was written before `timeout`.
    Sent,
    /// The caller dropped the handle or update receiver while the write was pending.
    Stopped,
    /// The write timed out or the socket errored.
    Failed,
}

/// Writes `frame` within `timeout`, aborting immediately if the handle or update receiver closes.
///
/// The `Unpin` bound on `S` lets `socket.send` take `&mut socket` without pinning the stream.
async fn send_or_stop<S>(
    socket: &mut tokio_tungstenite::WebSocketStream<S>,
    frame: Frame,
    timeout: Duration,
    outbound: &mut mpsc::Receiver<ClientFrame>,
    updates: &mpsc::Sender<Update>,
) -> SendResult
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::select! {
        res = time::timeout(timeout, socket.send(frame)) => match res {
            Ok(Ok(())) => SendResult::Sent,
            Ok(Err(_)) | Err(_) => SendResult::Failed,
        },
        () = updates.closed() => SendResult::Stopped,
        () = wait_outbound_closed(outbound) => SendResult::Stopped,
    }
}

/// Sends `update`, stopping immediately if the update receiver closes or the handle is dropped.
///
/// Tries `try_send` first so an open buffer never touches `outbound`; only falls back to racing
/// `send` against handle drop when the update buffer is full.
async fn deliver(updates: &mpsc::Sender<Update>, outbound: &mut mpsc::Receiver<ClientFrame>, update: Update) -> bool {
    match updates.try_send(update) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Closed(_)) => false,
        Err(mpsc::error::TrySendError::Full(update)) => tokio::select! {
            res = updates.send(update) => res.is_ok(),
            () = wait_outbound_closed(outbound) => false,
        },
    }
}

/// Builds the WebSocket upgrade request for `/gateway` with auth and workspace headers.
///
/// # Errors
///
/// Returns an [`ApiError`] if the token or workspace is missing, or if any header value is invalid.
pub(crate) fn build_request(api: &Api) -> Result<tungstenite::http::Request<()>, ApiError> {
    let token = api.token().ok_or_else(|| ApiError::new(ErrorCode::Unauthenticated, "Sign in first."))?;
    let workspace = api.workspace().ok_or_else(|| ApiError::invalid("Choose a workspace first."))?;
    let mut request = api
        .gateway_url()
        .as_str()
        .into_client_request()
        .map_err(|_| ApiError::invalid("The server address isn't valid for a gateway connection."))?;
    let mut auth = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
        .map_err(|_| ApiError::new(ErrorCode::Unauthenticated, "Your sign-in token isn't valid. Sign in again."))?;
    let ws_header = HeaderValue::from_str(&workspace.to_string()).map_err(|_| ApiError::invalid("That workspace ID isn't valid."))?;
    let headers = request.headers_mut();
    auth.set_sensitive(true);
    headers.insert(AUTHORIZATION, auth);
    headers.insert(WORKSPACE_HEADER, ws_header);
    if api.diagnostic_trace().is_some() {
        headers.insert("x-rivet-diagnostic-scope", HeaderValue::from(crate::api::diagnostic_scope(workspace)));
    }
    Ok(request)
}

/// Returns a terminal [`ApiError`] when the WebSocket handshake fails with HTTP 401 or 403.
///
/// Returns `None` for other failures so the caller retries them as transient disconnects.
fn signed_out_from_connect_error(error: &tungstenite::Error) -> Option<ApiError> {
    let tungstenite::Error::Http(response) = error else { return None };
    let status = response.status();
    if status != 401 && status != 403 {
        return None;
    }
    if let Some(body) = response.body().as_deref()
        && let Ok(api_error) = serde_json::from_slice::<ApiError>(body)
    {
        return Some(api_error);
    }
    let fallback = if status == 401 {
        ApiError::new(ErrorCode::Unauthenticated, "Your session has ended. Sign in again.")
    } else {
        ApiError::forbidden("You aren't a member of that workspace.")
    };
    Some(fallback)
}

/// Returns `true` when `code` means retrying with the same credentials cannot succeed.
fn is_terminal_auth_error(code: ErrorCode) -> bool {
    matches!(code, ErrorCode::Unauthenticated | ErrorCode::Forbidden)
}

/// Serializes `frame` into a JSON WebSocket text frame.
///
/// # Errors
///
/// Returns a [`serde_json::Error`] if serialization fails.
fn encode_frame(frame: &ClientFrame) -> Result<Frame, serde_json::Error> {
    serde_json::to_string(frame).map(Frame::text)
}

/// Sends a WebSocket close frame with a short timeout, ignoring errors.
///
/// Generic over any stream `S` so both plain TCP and TLS WebSockets use the same helper.
/// The `Unpin` bound allows `SinkExt::send` to poll `&mut socket`.
async fn close_quietly<S>(socket: &mut tokio_tungstenite::WebSocketStream<S>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let _ = time::timeout(CLOSE_TIMEOUT, socket.send(Frame::Close(None))).await;
}

/// Completes only when `outbound` closes (discarding any transient frames sent before connect).
async fn wait_outbound_closed(outbound: &mut mpsc::Receiver<ClientFrame>) {
    while outbound.recv().await.is_some() {}
}

/// Sleeps for `delay`, returning `false` immediately if the handle or update receiver was dropped.
async fn wait_or_closed(delay: Duration, outbound: &mut mpsc::Receiver<ClientFrame>, updates: &mpsc::Sender<Update>) -> bool {
    let sleep = time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            () = &mut sleep => return true,
            () = updates.closed() => return false,
            frame = outbound.recv() => {
                if frame.is_none() {
                    return false;
                }
            }
        }
    }
}

/// Exponential backoff starting at `initial`, capped at `max`, with ±25% jitter.
pub(crate) fn backoff_delay(attempt: u32, initial: Duration, max: Duration) -> Duration {
    let factor = 1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX);
    let base = initial.saturating_mul(factor).min(max);
    let jitter = rand::random_range(0.75_f64..=1.25_f64);
    Duration::from_secs_f64((base.as_secs_f64() * jitter).min(max.as_secs_f64()))
}

#[cfg(test)]
mod tests {
    //! Unit tests for backoff timing, ping/pong reconnects, and terminal close frames.

    use super::*;

    /// Checks exponential backoff bounds and ±25% jitter across attempts.
    #[test]
    fn backoff_grows_and_caps_with_jitter() {
        for _ in 0..50 {
            let first = backoff_delay(0, INITIAL_BACKOFF, MAX_BACKOFF);
            assert!(first >= Duration::from_millis(375) && first <= Duration::from_millis(625));
            let late = backoff_delay(10, INITIAL_BACKOFF, MAX_BACKOFF);
            assert!(late >= Duration::from_millis(22_500) && late <= MAX_BACKOFF);
        }
    }

    /// Verifies missing pongs trigger reconnect from the last sequence and dropping stops the task.
    #[tokio::test]
    async fn missing_pong_drops_and_reconnects_and_drop_stops_task() {
        use rivet_core::WorkspaceId;
        use rivet_core::account::Secret;
        use tokio::net::TcpListener;
        use url::Url;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Connection 1: answer Hello with Ready, then ignore Ping so client times out.
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(serde_json::from_str::<ClientFrame>(&hello).unwrap(), ClientFrame::Hello { seq: EventSeq(3) });
            ws.send(Frame::text(serde_json::to_string(&ServerFrame::Ready { seq: EventSeq(5), active: vec![] }).unwrap())).await.unwrap();
            let ping = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(serde_json::from_str::<ClientFrame>(&ping).unwrap(), ClientFrame::Ping);
            // Deliberately send no Pong; hold socket open until client gives up and disconnects.
            let _ = ws.next().await;

            // Connection 2: verify client resumes from seq 5 (the Ready seq), answer Pong, then wait for close.
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let hello = ws.next().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(serde_json::from_str::<ClientFrame>(&hello).unwrap(), ClientFrame::Hello { seq: EventSeq(5) });
            ws.send(Frame::text(serde_json::to_string(&ServerFrame::Ready { seq: EventSeq(5), active: vec![] }).unwrap())).await.unwrap();
            while let Some(Ok(frame)) = ws.next().await {
                if let Frame::Text(ref text) = frame
                    && serde_json::from_str::<ClientFrame>(text).unwrap() == ClientFrame::Ping
                {
                    ws.send(Frame::text(serde_json::to_string(&ServerFrame::Pong).unwrap())).await.unwrap();
                } else if matches!(frame, Frame::Close(_)) {
                    break;
                }
            }
        });

        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap())
            .unwrap()
            .with_token(Secret::new("tok"))
            .with_workspace(WorkspaceId::new());
        let timings = Timings {
            initial_backoff: Duration::from_millis(40),
            max_backoff: Duration::from_millis(200),
            stable_after: Duration::from_millis(100),
            ping_interval: Duration::from_millis(50),
            pong_timeout: Duration::from_millis(60),
            handshake_timeout: Duration::from_secs(2),
            send_timeout: Duration::from_secs(2),
        };
        let (handle, mut updates) = connect_with_timings(api, EventSeq(3), timings);

        assert_eq!(time::timeout(Duration::from_secs(2), updates.recv()).await.unwrap(), Some(Update::Connecting));
        assert_eq!(time::timeout(Duration::from_secs(2), updates.recv()).await.unwrap(), Some(Update::Online { active: vec![] }));
        assert!(matches!(time::timeout(Duration::from_secs(2), updates.recv()).await.unwrap(), Some(Update::Offline { .. })));
        assert_eq!(time::timeout(Duration::from_secs(2), updates.recv()).await.unwrap(), Some(Update::Connecting));
        assert_eq!(time::timeout(Duration::from_secs(2), updates.recv()).await.unwrap(), Some(Update::Online { active: vec![] }));

        // Dropping the handle closes the connection cleanly and ends the receiver.
        drop(handle);
        assert_eq!(time::timeout(Duration::from_secs(2), updates.recv()).await.unwrap(), None);
        time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap();
    }

    /// Verifies a `Closing` frame with an auth error ends the gateway without retrying.
    #[tokio::test]
    async fn closing_with_auth_error_stops_retrying() {
        use rivet_core::WorkspaceId;
        use rivet_core::account::Secret;
        use tokio::net::TcpListener;
        use url::Url;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            let closing = ServerFrame::Closing { error: ApiError::forbidden("Removed.") };
            ws.send(Frame::text(serde_json::to_string(&closing).unwrap())).await.unwrap();
        });

        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap())
            .unwrap()
            .with_token(Secret::new("tok"))
            .with_workspace(WorkspaceId::new());
        let (_handle, mut updates) = connect(api, EventSeq::ZERO);
        assert_eq!(time::timeout(Duration::from_secs(2), updates.recv()).await.unwrap(), Some(Update::Connecting));
        assert!(matches!(
            time::timeout(Duration::from_secs(2), updates.recv()).await.unwrap(),
            Some(Update::SignedOut(err)) if err.code == ErrorCode::Forbidden
        ));
        assert_eq!(time::timeout(Duration::from_secs(2), updates.recv()).await.unwrap(), None);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn pings_are_not_postponed_by_incoming_events() {
        use rivet_core::WorkspaceId;
        use rivet_core::account::Secret;
        use tokio::net::TcpListener;
        use url::Url;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            ws.send(Frame::text(serde_json::to_string(&ServerFrame::Ready { seq: EventSeq(1), active: vec![] }).unwrap())).await.unwrap();

            // Send an event every 15 ms while ping_interval is 60 ms; client must still ping.
            let mut ticker = time::interval(Duration::from_millis(15));
            let mut seq = 2;
            let got_ping = time::timeout(Duration::from_millis(350), async {
                loop {
                    tokio::select! {
                        _ = ticker.tick() => {
                            let ev = ServerFrame::Event { seq: EventSeq(seq), event: Event::Unknown };
                            seq += 1;
                            ws.send(Frame::text(serde_json::to_string(&ev).unwrap())).await.unwrap();
                        }
                        frame = ws.next() => {
                            if let Some(Ok(Frame::Text(text))) = frame
                                && serde_json::from_str::<ClientFrame>(&text).unwrap() == ClientFrame::Ping
                            {
                                return true;
                            }
                        }
                    }
                }
            })
            .await
            .unwrap_or(false);
            assert!(got_ping, "client must ping on schedule even while events keep arriving");
        });

        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap())
            .unwrap()
            .with_token(Secret::new("tok"))
            .with_workspace(WorkspaceId::new());
        let timings = Timings {
            initial_backoff: Duration::from_millis(40),
            max_backoff: Duration::from_millis(200),
            stable_after: Duration::from_millis(100),
            ping_interval: Duration::from_millis(60),
            pong_timeout: Duration::from_millis(200),
            handshake_timeout: Duration::from_secs(2),
            send_timeout: Duration::from_secs(2),
        };
        let (handle, mut updates) = connect_with_timings(api, EventSeq(1), timings);
        let drain = tokio::spawn(async move { while updates.recv().await.is_some() {} });
        server.await.unwrap();
        drop(handle);
        drain.await.unwrap();
    }

    #[tokio::test]
    async fn dropping_handle_unblocks_full_updates_channel() {
        use rivet_core::WorkspaceId;
        use rivet_core::account::Secret;
        use tokio::net::TcpListener;
        use url::Url;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (flooded_tx, flooded_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = ws.next().await;
            ws.send(Frame::text(serde_json::to_string(&ServerFrame::Ready { seq: EventSeq(1), active: vec![] }).unwrap())).await.unwrap();
            for seq in 2..(UPDATE_BUFFER as i64 + 20) {
                let ev = ServerFrame::Event { seq: EventSeq(seq), event: Event::Unknown };
                let _ = ws.send(Frame::text(serde_json::to_string(&ev).unwrap())).await;
            }
            let _ = flooded_tx.send(());
            // Once the client drops its handle, the gateway task must close the socket promptly.
            let closed = time::timeout(Duration::from_secs(1), async {
                loop {
                    match ws.next().await {
                        Some(Ok(Frame::Close(_))) | None | Some(Err(_)) => return true,
                        Some(Ok(_)) => {}
                    }
                }
            })
            .await
            .unwrap_or(false);
            assert!(closed, "dropping handle must stop a task blocked on a full updates channel");
        });

        let api = Api::new(Url::parse(&format!("http://{addr}")).unwrap())
            .unwrap()
            .with_token(Secret::new("tok"))
            .with_workspace(WorkspaceId::new());
        // Keep `_updates` alive without reading from it so its buffer fills completely.
        let (handle, _updates) = connect(api, EventSeq(1));
        flooded_rx.await.unwrap();
        time::sleep(Duration::from_millis(50)).await;
        drop(handle);
        server.await.unwrap();
    }
}
