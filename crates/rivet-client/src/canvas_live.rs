//! One canvas subscription. The editor owns the only copy of the pending queue.
//!
//! The wire task waits for the editor to consume each update before reading the next
//! batch. A reload can change both the first batch and all of its dependants.

use crate::{
    Api, CanvasBatch, CanvasDocument,
    gateway::{self, Timings},
};
use futures_util::{SinkExt, StreamExt};
use rivet_core::{
    CanvasId, CanvasSeq, ErrorCode,
    canvas::{self, CanvasClientFrame as Out, CanvasCursor, CanvasServerFrame as In, SyncOutput},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{self, Instant, timeout},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

/// The part of the document that can go on the wire now.
#[derive(Clone, PartialEq, Eq)]
struct Head {
    /// Last log entry or snapshot the editor has applied.
    since: CanvasSeq,
    /// Only one batch may be in flight.
    batch: Option<CanvasBatch>,
    /// New positions replace older positions during a network outage.
    cursor: Option<CanvasCursor>,
}

impl Head {
    /// Takes the first edit only, even after a long offline session.
    fn new(doc: &CanvasDocument, cursor: Option<CanvasCursor>) -> Self {
        Self { since: doc.seq(), batch: doc.pending_batches().first().cloned(), cursor }
    }
}

/// Dropping this handle cancels the active transport, including any retry timer.
pub struct Handle {
    /// The latest queue head and cursor, shared with the wire task.
    head: watch::Sender<Head>,
    /// Cancels the task even while the server is unreachable.
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Handle {
    /// Publishes edits, acknowledgements and cursor movement without waiting for IO.
    pub fn publish(&self, doc: &CanvasDocument, cursor: Option<CanvasCursor>) {
        let head = Head::new(doc, cursor);
        self.head.send_if_modified(|old| {
            if *old == head {
                return false;
            }
            *old = head;
            true
        });
    }
}

/// A server update or a change of transport.
pub enum Update {
    /// A socket frame, or its equivalent from the HTTP fallback.
    Frame(In),
    /// The live connection ended. Clear all ephemeral viewers.
    Offline,
    /// HTTP catch-up succeeded. Cursors are unavailable.
    Polling,
    /// The canvas is no longer accessible.
    Revoked,
    /// The server refused an edit. Keep its contents in memory.
    Refused,
}

/// Holds the transport until the editor publishes its updated queue.
pub struct Delivery {
    /// The change to consume.
    pub update: Update,
    /// Dropping this sender releases the receiver waiting in the wire task.
    _receipt: oneshot::Sender<()>,
}

impl Delivery {
    /// Releases the transport only after the owner has published its rebased queue.
    pub fn consume(self, apply: impl FnOnce(Update)) {
        apply(self.update);
        drop(self._receipt);
    }
}

/// Connects with the current account and workspace. Keep the handle while the document is open.
///
/// # Panics
/// Call this inside a Tokio runtime.
#[must_use]
pub fn connect(api: Api, canvas: CanvasId, doc: &CanvasDocument) -> (Handle, mpsc::Receiver<Delivery>) {
    let (head, rx) = watch::channel(Head::new(doc, None));
    let (tx, updates) = mpsc::channel(1);
    let task = tokio::spawn(Link { api, canvas, head: rx, tx, t: Timings::default(), online: None, refresh: false }.run());
    (Handle { head, task }, updates)
}

/// State retained across attempts. No second copy of the document is needed.
struct Link {
    /// Workspace-scoped HTTP client.
    api: Api,
    /// Document to follow.
    canvas: CanvasId,
    /// Current sendable batch.
    head: watch::Receiver<Head>,
    /// Ordered delivery to the editor.
    tx: mpsc::Sender<Delivery>,
    /// Same deadlines and backoff as the gateway.
    t: Timings,
    /// Start of the last successful connection.
    online: Option<Instant>,
    /// A replayed HTTP receipt requires a new base even if the next GET fails.
    refresh: bool,
}

/// Converts a catch-up response into the same ordered stream as a live connection.
fn frames(sync: SyncOutput) -> Vec<In> {
    match sync {
        SyncOutput::Ops { ops, .. } => ops.into_iter().map(|entry| In::Ops { entry }).collect(),
        SyncOutput::Reload { seq, snapshot, .. } => vec![In::Reload { seq, snapshot }],
    }
}

/// Updates only the document. The caller handles presence, permissions and notifications.
pub fn apply(doc: &mut CanvasDocument, frame: &In) {
    match frame {
        In::Ops { entry } => {
            doc.apply_log_entry(entry);
        }
        In::Ack { op_id, seq } => doc.ack_local(*op_id, *seq),
        In::Reload { snapshot, seq } if *seq >= doc.seq() => doc.replace_snapshot(snapshot, *seq),
        _ => {}
    }
}

/// Errors that require the editor to forget the document.
fn revoked(code: ErrorCode) -> bool {
    matches!(code, ErrorCode::Unauthenticated | ErrorCode::NotFound | ErrorCode::Forbidden)
}

impl Link {
    /// Waits for the owner to rebase its edits before sending anything else.
    async fn deliver(&self, update: Update) -> Option<()> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(Delivery { update, _receipt: tx }).await.ok()?;
        let _ = rx.await;
        Some(())
    }

    /// Reconnects with jitter. A healthy connection resets the failure count.
    async fn run(mut self) {
        let mut attempt = 0;
        while !self.tx.is_closed() {
            if !self.refresh && self.socket().await.is_some() {
                return;
            }
            if self.online.take().is_some_and(|start| start.elapsed() >= self.t.stable_after) {
                attempt = 0;
            }
            if self.deliver(Update::Offline).await.is_none() {
                return;
            }
            let delay = gateway::backoff_delay(attempt, self.t.initial_backoff, self.t.max_backoff);
            attempt = attempt.saturating_add(1);
            let retry = Instant::now() + delay;
            loop {
                if let Err(code) = self.http().await {
                    if revoked(code) {
                        self.deliver(Update::Revoked).await;
                        return;
                    }
                    break;
                }
                if Instant::now() >= retry {
                    break;
                }
                tokio::select! {
                    _ = time::sleep_until(retry) => break,
                    _ = time::sleep(std::time::Duration::from_secs(3)) => {},
                    // Cursor movement alone never starts another HTTP request.
                    _ = self.head.wait_for(|head| head.batch.is_some()) => {},
                }
            }
            time::sleep_until(retry).await;
        }
    }

    /// Fetches a full base after a conflict or duplicate receipt, even at the same sequence.
    async fn reload(&mut self) -> Result<(), ErrorCode> {
        self.refresh = true;
        let view = self.api.call(canvas::Get { canvas: self.canvas }).await.map_err(|e| e.code)?;
        self.deliver(Update::Frame(In::Access { access: view.access })).await;
        self.deliver(Update::Frame(In::Reload { seq: view.canvas.seq, snapshot: view.snapshot })).await;
        self.refresh = false;
        Ok(())
    }

    /// Polls for remote work before sending dependent edits in order.
    async fn http(&mut self) -> Result<(), ErrorCode> {
        let canvas = self.canvas;
        if self.refresh {
            self.reload().await?;
        }
        let since = self.head.borrow().since;
        let sync = self.api.call(canvas::Sync { canvas, since }).await.map_err(|e| e.code)?;
        for frame in frames(sync) {
            self.deliver(Update::Frame(frame)).await;
        }
        self.deliver(Update::Polling).await;
        for _ in 0..32 {
            let Some(CanvasBatch { op_id, ops }) = self.head.borrow_and_update().batch.clone() else { break };
            match self.api.call(canvas::Apply { canvas, op_id, ops }).await {
                Ok(out) => {
                    self.deliver(Update::Frame(In::Ack { op_id, seq: out.seq })).await;
                    if out.replayed || out.compacted {
                        self.reload().await?;
                    }
                }
                Err(e) if e.code == ErrorCode::Conflict => {
                    self.reload().await?;
                    break;
                }
                Err(e) if matches!(e.code, ErrorCode::Forbidden | ErrorCode::Invalid) => {
                    self.reload().await?;
                    self.deliver(Update::Refused).await;
                    return Err(ErrorCode::Invalid);
                }
                Err(e) => return Err(e.code),
            }
        }
        Ok(())
    }

    /// Returns success only for a terminal close. Transport failures enter HTTP fallback.
    async fn socket(&mut self) -> Option<()> {
        let mut req = gateway::build_request(&self.api).ok()?;
        let mut url = self.api.gateway_url();
        url.path_segments_mut().ok()?.pop().extend(["canvases", &self.canvas.to_string(), "live"]);
        *req.uri_mut() = url.as_str().parse().ok()?;
        let (mut ws, _) = timeout(self.t.handshake_timeout, connect_async(req)).await.ok()?.ok()?;
        let mut deadline = Instant::now() + self.t.handshake_timeout;
        let mut ping = false;
        let mut editable = false;
        let mut sent = None;
        let mut cursor = None;
        // Keep the last movement when a burst is faster than the server's cursor limit.
        let mut cursor_due = Instant::now();
        let mut next = Some(Out::Hello { since: self.head.borrow().since });
        loop {
            let head = self.head.borrow_and_update().clone();
            if self.online.is_some() && next.is_none() {
                if editable
                    && let Some(batch) = head.batch
                    && sent != Some(batch.op_id)
                {
                    sent = Some(batch.op_id);
                    next = Some(Out::Apply { op_id: batch.op_id, ops: batch.ops });
                } else if cursor != head.cursor && Instant::now() >= cursor_due {
                    cursor_due = Instant::now() + std::time::Duration::from_millis(90);
                    cursor = head.cursor;
                    next = Some(Out::Cursor { cursor });
                }
            }
            if let Some(frame) = next.take() {
                let text = serde_json::to_string(&frame).ok()?;
                if text.len() > canvas::MAX_LIVE_FRAME {
                    return None;
                }
                timeout(self.t.send_timeout, ws.send(Message::Text(text.into()))).await.ok()?.ok()?;
                continue;
            }
            let incoming = tokio::select! {
                _ = self.head.changed() => continue,
                _ = time::sleep_until(cursor_due), if self.online.is_some() && cursor != head.cursor => continue,
                _ = time::sleep_until(deadline) => {
                    if ping || self.online.is_none() {
                        return None;
                    }
                    ping = true;
                    deadline = Instant::now() + self.t.pong_timeout;
                    next = Some(Out::Ping);
                    continue;
                }
                incoming = ws.next() => incoming?.ok()?,
            };
            let frame = match incoming {
                Message::Text(text) => serde_json::from_str::<In>(&text).ok()?,
                Message::Ping(_) => {
                    timeout(self.t.send_timeout, ws.flush()).await.ok()?.ok()?;
                    continue;
                }
                Message::Pong(_) => continue,
                _ => return None,
            };
            match &frame {
                In::Ready { access, .. } => {
                    self.online = Some(Instant::now());
                    editable = access.can_edit();
                    deadline = Instant::now() + self.t.ping_interval;
                }
                In::Pong => {
                    ping = false;
                    deadline = Instant::now() + self.t.ping_interval;
                    continue;
                }
                In::Closing { error } if revoked(error.code) => return self.deliver(Update::Revoked).await,
                In::Closing { .. } => return None,
                In::Error { error, .. } if error.code == ErrorCode::Invalid => {
                    self.deliver(Update::Refused).await?;
                    editable = false;
                    continue;
                }
                In::Error { .. } => return None,
                In::Access { access } => editable = access.can_edit(),
                // A replay acknowledgement can precede a mandatory reload. If the socket
                // drops in that gap, the HTTP fallback must fetch the full base.
                In::Ack { seq, .. } if *seq <= self.head.borrow().since => self.refresh = true,
                In::Reload { .. } => {
                    sent = None;
                    self.refresh = false;
                }
                _ => {}
            }
            self.deliver(Update::Frame(frame)).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    //! Receipt and reload ordering at the transport boundary.
    use super::*;
    use rivet_core::canvas::BlockKind;
    use uuid::Uuid;

    /// A receipt can arrive before another replica's cleanup.
    #[test]
    fn receipt_keeps_replay_position() {
        let mut doc = CanvasDocument::new(Uuid::new_v4());
        let (_, batch) = doc.insert_block(0, BlockKind::Paragraph);
        apply(&mut doc, &In::Ack { op_id: batch.op_id, seq: CanvasSeq(7) });
        assert!(Head::new(&doc, None).batch.is_none());
        assert_eq!(doc.seq(), CanvasSeq::ZERO);
    }

    /// A new base must retain the unconfirmed operation's identity.
    #[test]
    fn http_reload_preserves_retry_id() {
        let mut doc = CanvasDocument::new(Uuid::new_v4());
        let snapshot = doc.to_snapshot();
        let (_, batch) = doc.insert_block(0, BlockKind::Quote);
        for frame in frames(SyncOutput::Reload { seq: CanvasSeq(3), snapshot, blocks: vec![] }) {
            apply(&mut doc, &frame);
        }
        let head = Head::new(&doc, None);
        assert_eq!(head.since, CanvasSeq(3));
        assert_eq!(head.batch.expect("the unsent block is still queued").op_id, batch.op_id);
    }
}
