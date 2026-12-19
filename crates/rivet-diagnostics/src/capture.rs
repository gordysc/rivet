//! Bounded, content-free history shared by the proxy, sampler and window.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use serde::Serialize;

/// Number of recent records available for inspection and export.
const LIMIT: usize = 4096;
/// One point per second for two minutes.
pub const HISTORY: usize = 120;

/// Which component produced a record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum Source {
    /// HTTP exchange, including upgrade requests.
    #[default]
    Http,
    /// WebSocket frame or connection change.
    Gateway,
    /// Desktop process.
    Client,
    /// API process.
    Server,
    /// Diagnostic tool itself.
    Proxy,
}

/// One observation. Only static labels and numbers can cross the capture boundary.
#[derive(Clone, Copy, Default, Serialize)]
pub struct Record {
    /// Monotonically increasing row key.
    pub id: u64,
    /// Milliseconds since the proxy started.
    pub at_ms: u64,
    /// Component that made the observation.
    pub source: Source,
    /// Request or socket number shared by the handshake and all its frames.
    pub connection: Option<u64>,
    /// Verb, direction or log severity.
    pub kind: &'static str,
    /// Known method, event or fixed log message.
    pub name: &'static str,
    /// HTTP response code, when available.
    pub status: Option<u16>,
    /// An unsuccessful exchange, warning or error.
    pub problem: bool,
    /// Time until response headers arrived.
    pub headers_us: Option<u64>,
    /// Time until the body finished or the exchange stopped.
    pub elapsed_us: Option<u64>,
    /// Request or client frame payload bytes.
    pub up: u64,
    /// Response or server frame payload bytes.
    pub down: u64,
    /// Gateway resume or event position.
    pub seq: Option<u64>,
}

/// One process at a point in time.
#[derive(Clone, Copy, Default, Serialize)]
pub struct Usage {
    /// Process ID on this machine.
    pub pid: u32,
    /// Percentage of one logical core.
    pub cpu: f32,
    /// Resident bytes.
    pub memory: u64,
    /// Cumulative disk reads in bytes.
    pub read: u64,
    /// Cumulative disk writes in bytes.
    pub written: u64,
}

/// Correlated process and traffic measurements.
#[derive(Clone, Copy, Default, Serialize)]
pub struct Sample {
    /// Milliseconds since startup.
    pub at_ms: u64,
    /// Client, server and proxy, in that order. Missing processes leave a gap.
    pub processes: [Option<Usage>; 3],
    /// Payload bytes per second toward the server.
    pub sent: f32,
    /// Payload bytes per second toward the client.
    pub received: f32,
}

/// A consistent snapshot for one refresh or JSON export.
#[derive(Clone, Default, Serialize)]
pub struct Capture {
    /// Recent records, oldest first.
    pub records: VecDeque<Record>,
    /// Recent process and traffic history.
    pub samples: VecDeque<Sample>,
    /// Total observed rows, including those that aged out.
    pub count: u64,
    /// Bytes sent, including uploads in progress.
    pub up: u64,
    /// Bytes received, including downloads in progress.
    pub down: u64,
    /// HTTP requests awaiting completion.
    pub active: usize,
    /// Open gateway tunnels.
    pub sockets: usize,
    /// Last allocated request number.
    #[serde(skip)]
    pub next: u64,
}

impl Capture {
    /// Retains the newest rows even when the window is frozen.
    pub fn push(&mut self, mut row: Record) {
        self.count += 1;
        row.id = self.count;
        if self.records.len() == LIMIT {
            self.records.pop_front();
        }
        self.records.push_back(row);
    }

    /// Adds a sample and evicts the oldest one if needed.
    pub fn sample(&mut self, point: Sample) {
        if self.samples.len() == HISTORY {
            self.samples.pop_front();
        }
        self.samples.push_back(point);
    }
}

/// A shared clock and short critical sections. Never hold the guard across IO.
#[derive(Clone)]
pub struct Monitor {
    /// Common origin for every producer.
    start: Instant,
    /// One bounded history, independent of the number of connections.
    capture: Arc<Mutex<Capture>>,
}

impl Monitor {
    /// Starts an empty session.
    pub fn new() -> Self {
        Self { start: Instant::now(), capture: Arc::default() }
    }

    /// Keeps the proxy usable even if another producer panicked.
    pub fn lock(&self) -> MutexGuard<'_, Capture> {
        self.capture.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Monotonic session time in milliseconds.
    pub fn now(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    /// Stamps the record when the observation completes.
    pub fn record(&self, row: Record) {
        self.lock().push(Record { at_ms: self.now(), ..row });
    }

    /// Records a fixed diagnostic with no free-form fields.
    pub fn log(&self, source: Source, kind: &'static str, name: &'static str) {
        self.record(Record { source, kind, name, problem: matches!(kind, "WARN" | "ERROR"), ..Record::default() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_windows_roll_over_without_reusing_keys() {
        let mut c = Capture::default();
        for _ in 0..=LIMIT {
            c.push(Record::default());
        }
        for at_ms in 0..=HISTORY as u64 {
            c.sample(Sample { at_ms, ..Sample::default() });
        }
        assert_eq!(c.records.len(), LIMIT);
        assert_eq!(c.records[0].id, 2);
        assert_eq!(c.samples.len(), HISTORY);
        assert_eq!(c.samples[0].at_ms, 1);
    }
}
