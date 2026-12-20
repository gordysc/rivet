//! Copies upgraded sockets unchanged and observes frames on a separate copy of the bytes.

use std::io::{self, Cursor};

use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::protocol::frame::FrameHeader;
use tokio_tungstenite::tungstenite::protocol::frame::coding::{Control, Data, OpCode};

use crate::capture::{Monitor, Record, Source};
use crate::labels::{TAGS, known};

/// Limits temporary JSON inspection. Larger frames still cross the tunnel and count in full.
const MAX_INSPECT: u64 = 128 * 1024;

/// Keeps control frames, masks, fragmentation and close codes intact in both directions.
pub async fn tunnel(
    client: OnUpgrade,
    server: OnUpgrade,
    monitor: Monitor,
    id: u64,
    scope: Option<u64>,
    mut cuts: tokio::sync::watch::Receiver<u64>,
) {
    let row = Record { scope, source: Source::Gateway, connection: Some(id), kind: "WS", ..Record::default() };
    let Ok((client, server)) = tokio::try_join!(client, server) else {
        monitor.record(Record { name: "Upgrade failed", problem: true, ..row });
        return;
    };
    monitor.lock().sockets += 1;
    let (cr, cw) = tokio::io::split(TokioIo::new(client));
    let (sr, sw) = tokio::io::split(TokioIo::new(server));
    let result = tokio::select! {
        result = async { tokio::try_join!(copy(cr, sw, &monitor, row, true), copy(sr, cw, &monitor, row, false)) } => result,
        _ = cuts.changed() => {
            monitor.log(Source::Proxy, "Condition", "Gateway cut");
            Err(io::Error::from(io::ErrorKind::ConnectionAborted))
        }
    };
    monitor.lock().sockets -= 1;
    monitor.record(Record { name: if result.is_err() { "Tunnel failed" } else { "Disconnected" }, problem: result.is_err(), ..row });
}

/// Forwards each chunk before parsing. Each half can make progress independently.
async fn copy(
    mut reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    monitor: &Monitor,
    row: Record,
    up: bool,
) -> io::Result<()> {
    let mut buf = [0; 8192];
    let mut decoder = Decoder::default();
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return writer.shutdown().await;
        }
        let rule = monitor.conditions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).rule;
        if rule.target.is_none() {
            let delay = rule.pace(n) + std::time::Duration::from_millis(rule.delay / 2);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
        writer.write_all(&buf[..n]).await?;
        decoder.feed(&buf[..n], monitor, row, up);
    }
}

/// Partial header or payload retained across arbitrary TCP read boundaries.
#[derive(Default)]
struct Decoder {
    /// At most one header, then only the current small text payload.
    buffer: Vec<u8>,
    /// Current header and declared payload length.
    frame: Option<(FrameHeader, u64)>,
    /// Payload bytes seen so far.
    seen: u64,
    /// Invalid framing stops observation without interrupting forwarding.
    invalid: bool,
}

impl Decoder {
    /// Accounts for payload bytes immediately, including frames split across sampling intervals.
    fn feed(&mut self, mut bytes: &[u8], monitor: &Monitor, row: Record, up: bool) {
        while !bytes.is_empty() && !self.invalid {
            if self.frame.is_none() {
                // A header has at most fourteen bytes. Never read ahead into the next frame.
                self.buffer.push(bytes[0]);
                bytes = &bytes[1..];
                match FrameHeader::parse(&mut Cursor::new(&self.buffer)) {
                    Ok(None) => continue,
                    Ok(header) => self.frame = header,
                    Err(_) => {
                        self.invalid = true;
                        monitor.record(Record { name: "Invalid frame header", problem: true, ..row });
                        return;
                    }
                }
                self.buffer.clear();
                self.seen = 0;
            }
            let Some((header, length)) = &self.frame else { break };
            let n = (*length - self.seen).min(bytes.len() as u64);
            if *length <= MAX_INSPECT && header.opcode == OpCode::Data(Data::Text) {
                self.buffer.extend_from_slice(&bytes[..n as usize]);
            }
            bytes = &bytes[n as usize..];
            self.seen += n;
            if up {
                monitor.lock().up += n;
            } else {
                monitor.lock().down += n;
            }
            if self.seen == *length {
                if let Some(mask) = header.mask {
                    for (i, byte) in self.buffer.iter_mut().enumerate() {
                        *byte ^= mask[i % 4];
                    }
                }
                let (name, seq) = describe(header, &self.buffer);
                monitor.record(Record {
                    name,
                    seq,
                    kind: if up { "Send" } else { "Receive" },
                    up: if up { *length } else { 0 },
                    down: if up { 0 } else { *length },
                    problem: matches!(name, "closing" | "reload"),
                    ..row
                });
                self.buffer.clear();
                self.frame = None;
            }
        }
    }
}

/// Reads only the tags and position. Serde skips other fields, including chat text.
#[derive(Deserialize)]
struct Envelope<'a> {
    /// Outer frame tag.
    #[serde(rename = "type")]
    tag: &'a str,
    /// Position of a hello, ready or event.
    seq: Option<u64>,
    /// Inner durable change.
    event: Option<Tag<'a>>,
    /// Inner transient update.
    signal: Option<Tag<'a>>,
}

/// A nested event or signal discriminator.
#[derive(Deserialize)]
struct Tag<'a> {
    /// Borrowed only while inspecting this frame.
    #[serde(rename = "type")]
    tag: &'a str,
}

/// Returns a fixed description even for unknown protocols or oversized messages.
fn describe(header: &FrameHeader, data: &[u8]) -> (&'static str, Option<u64>) {
    let name = match header.opcode {
        OpCode::Control(Control::Close) => "Close",
        OpCode::Control(Control::Ping) => "Control ping",
        OpCode::Control(Control::Pong) => "Control pong",
        OpCode::Data(Data::Text) if header.is_final => {
            if let Ok(value) = serde_json::from_slice::<Envelope>(data) {
                let tag = value.event.or(value.signal).map_or(value.tag, |inner| inner.tag);
                return (known(TAGS, tag).unwrap_or("Unknown tag"), value.seq);
            }
            "Text"
        }
        OpCode::Data(Data::Binary) => "Binary",
        _ => "Fragment",
    };
    (name, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_headers_empty_frames_and_oversized_payloads_keep_the_next_frame_aligned() {
        let monitor = Monitor::new();
        let mut decoder = Decoder::default();
        let row = Record { source: Source::Gateway, ..Record::default() };
        let mut header = vec![0x89, 0, 0x81, 127];
        header.extend_from_slice(&(MAX_INSPECT + 1).to_be_bytes());
        for byte in header {
            decoder.feed(&[byte], &monitor, row, false);
        }
        decoder.feed(&vec![0; MAX_INSPECT as usize + 1], &monitor, row, false);
        assert!(decoder.buffer.capacity() < 1024);
        decoder.feed(b"\x81\x0f{\"type\":\"pong\"}", &monitor, row, false);
        let c = monitor.lock();
        assert_eq!(c.down, MAX_INSPECT + 16);
        assert_eq!(c.records.iter().map(|r| r.name).collect::<Vec<_>>(), ["Control ping", "Text", "pong"]);
    }
}
