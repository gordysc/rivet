//! Bounded, content-free history shared by the proxy, sampler and window.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// Number of recent records available for inspection and export.
pub const LIMIT: usize = 4096;
/// One point per second for two minutes.
pub const HISTORY: usize = 120;

/// Which component produced a record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, serde::Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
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

/// Always points at an allowlisted protocol or diagnostic label.
type Label = &'static str;

/// One observation. Only static labels and numbers can cross the capture boundary.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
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
    #[serde(deserialize_with = "crate::labels::label")]
    pub kind: Label,
    /// Known method, event or fixed log message.
    #[serde(deserialize_with = "crate::labels::label")]
    pub name: Label,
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
    /// First position committed by this request, inclusive.
    pub first_seq: Option<u64>,
    /// Temporary operation number shared by client, HTTP and server.
    pub trace: Option<u64>,
    /// Client-local sequence namespace.
    pub scope: Option<u64>,
    /// Rune redraw number.
    pub frame_id: Option<u64>,
    /// Numeric measurements specific to this observation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Details>,
    /// The observation triggered an automatic snapshot.
    pub incident: bool,
}

/// Fixed schemas prevent arbitrary structured log fields from entering snapshots.
#[derive(Clone, Copy, Serialize, Deserialize, Debug)]
pub enum Details {
    /// CPU wall time per stage, frame budget and tree size.
    Frame(Frame),
    /// Process-wide Postgres, worker and gateway counters.
    Health(Health),
    /// Retained timelines, threads, messages, loaded lists and canvases.
    Cache([u64; 5]),
}
/// One main-window redraw attempt.
#[derive(Clone, Copy, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct Frame {
    /// View construction in microseconds.
    pub view_us: u64,
    /// Input dispatch in microseconds.
    pub input_us: u64,
    /// Layout work in microseconds.
    pub layout_us: u64,
    /// Paint work in microseconds.
    pub paint_us: u64,
    /// Command encoding in microseconds.
    pub encode_us: u64,
    /// One refresh interval in microseconds.
    pub budget_us: u64,
    /// Live layout nodes.
    pub nodes: u64,
    /// Cumulative full view rebuilds.
    pub rebuilds: u64,
    /// Rune skipped presentation.
    pub skipped: bool,
}

/// One sample of existing server counters.
#[derive(Clone, Copy, Serialize, Deserialize, Default, Debug)]
#[serde(default)]
pub struct Health {
    /// Connections in use.
    pub busy: u64,
    /// Idle connections.
    pub idle: u64,
    /// Pool limit.
    pub capacity: u64,
    /// Total failed worker runs.
    pub failures: u64,
    /// Worker with the most failures, empty when no worker has failed.
    #[serde(deserialize_with = "crate::labels::label")]
    pub failing: Label,
    /// Worker with the oldest due item, empty when no work is overdue.
    #[serde(deserialize_with = "crate::labels::label")]
    pub delayed: Label,
    /// Oldest due work in milliseconds.
    pub oldest: u64,
    /// Events committed.
    pub published: u64,
    /// Events delivered.
    pub delivered: u64,
    /// Slow sockets dropped.
    pub dropped: u64,
    /// Cumulative pool acquisition time in microseconds.
    pub wait_us: u64,
    /// Pool acquisitions.
    pub acquisitions: u64,
}

/// One process at a point in time.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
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
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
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
#[derive(Clone, Default, Serialize, Deserialize)]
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
    /// Outstanding exchanges keyed by proxy number. Each timestamp marks the start.
    #[serde(default)]
    pub pending: BTreeMap<u64, Record>,
    /// Latest incident and its preceding history. A snapshot never points to itself.
    #[serde(skip)]
    pub incident: Option<Arc<Capture>>,
    /// Session time at snapshot creation.
    #[serde(default)]
    pub now_ms: u64,
}

impl Capture {
    /// Retains the newest rows even when the window is frozen.
    pub fn push(&mut self, mut row: Record) {
        self.count += 1;
        row.id = self.count;
        if self.records.len() == LIMIT {
            self.records.pop_front();
        }
        row.incident |= (row.problem && matches!(row.name, "Process exited" | "window stalled" | "Tunnel failed"))
            || (row.source == Source::Http && row.elapsed_us.is_some_and(|us| us >= 500_000))
            || (row.kind == "Frame" && row.elapsed_us.is_some_and(|us| us >= 100_000));
        self.records.push_back(row);
        self.now_ms = self.now_ms.max(row.at_ms);
        if row.incident {
            self.incident = None;
            self.incident = Some(Arc::new(self.clone()));
        }
    }

    /// Adds a sample and evicts the oldest one if needed.
    pub fn sample(&mut self, point: Sample) {
        let surge = self.samples.back().is_some_and(|previous| {
            previous
                .processes
                .iter()
                .zip(point.processes)
                .any(|(a, b)| matches!((a,b),(Some(a),Some(b)) if a.pid==b.pid && b.memory.saturating_sub(a.memory)>=64*1024*1024))
        });
        if self.samples.len() == HISTORY {
            self.samples.pop_front();
        }
        self.samples.push_back(point);
        self.now_ms = self.now_ms.max(point.at_ms);
        if surge {
            self.push(Record {
                at_ms: point.at_ms,
                kind: "Incident",
                name: "Memory surge",
                source: Source::Proxy,
                incident: true,
                problem: true,
                ..Record::default()
            });
        }
    }
}

/// A shared clock and short critical sections. Never hold the guard across IO.
#[derive(Clone)]
pub struct Monitor {
    /// Common origin for every producer.
    start: Instant,
    /// One bounded history, independent of the number of connections.
    capture: Arc<Mutex<Capture>>,
    /// A small set of immutable agent snapshots, separate from the live history lock.
    archive: Arc<Mutex<BTreeMap<u64, Arc<Capture>>>>,
    /// A separate lock keeps simulation decisions independent of snapshot copies.
    pub conditions: Arc<Mutex<crate::conditions::Conditions>>,
    /// Wakes existing tunnels immediately on a simulated disconnect.
    pub cuts: tokio::sync::watch::Sender<u64>,
}

impl Monitor {
    /// Starts an empty session.
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
            capture: Arc::default(),
            archive: Arc::default(),
            conditions: Arc::default(),
            cuts: tokio::sync::watch::channel(0).0,
        }
    }

    /// Copies live state once, including the clock used to age unfinished calls.
    pub fn snapshot(&self) -> Capture {
        let mut snapshot = self.lock().clone();
        snapshot.now_ms = self.now();
        snapshot
    }

    /// Gives agents a stable, bounded copy. The seed avoids reusing IDs across console restarts.
    pub fn pin(&self, data: Capture) -> u64 {
        let mut archive = self.archive.lock().unwrap_or_else(PoisonError::into_inner);
        let id = archive.last_key_value().map_or_else(
            || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
            |(last, _)| last + 1,
        );
        if archive.len() >= 8 {
            archive.pop_first();
        }
        archive.insert(id, Arc::new(data));
        id
    }

    /// Fetches an immutable snapshot without falling back to unrelated live data.
    pub fn pinned(&self, id: u64) -> Option<Arc<Capture>> {
        self.archive.lock().unwrap_or_else(PoisonError::into_inner).get(&id).cloned()
    }

    /// Replaces the rule and records the change without exposing raw user input.
    pub fn configure(&self, rule: crate::conditions::Rule) {
        *self.conditions.lock().unwrap_or_else(PoisonError::into_inner) = crate::conditions::Conditions { rule, count: 0 };
        if rule.cut {
            self.cuts.send_modify(|n| *n = n.wrapping_add(1));
        }
        self.log(Source::Proxy, "Condition", rule.label);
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

/// HTTP statistics shared by the console and MCP.
#[derive(Serialize)]
pub struct MethodStats {
    /// Allowlisted route label.
    pub name: &'static str,
    /// Completed calls in this sample.
    pub calls: usize,
    /// Failed or interrupted calls.
    pub failed: usize,
    /// Combined payload bytes in both directions.
    pub bytes: u64,
    /// Median exchange duration in microseconds.
    pub median_us: u64,
    /// Nearest-rank 95th percentile in microseconds.
    pub p95_us: u64,
    /// Slowest exchange in microseconds.
    pub max_us: u64,
    /// Nearest-rank 99th percentile.
    pub p99_us: u64,
    /// Unsuccessful calls as a percentage.
    pub failure_pct: f64,
    /// Calls per second over the common observed interval, with a one-second minimum.
    pub calls_per_second: f64,
}

/// Nearest-rank percentile in a nonempty sorted sample.
fn percentile(sorted: &[u64], percent: usize) -> u64 {
    sorted[(sorted.len() * percent).div_ceil(100) - 1]
}

/// Groups completed HTTP exchanges and returns the largest p95 first.
pub fn rank_methods<'a>(rows: impl Iterator<Item = &'a Record>) -> Vec<MethodStats> {
    let mut groups = BTreeMap::new();
    let (mut first, mut last) = (u64::MAX, 0);
    for r in rows {
        first = first.min(r.at_ms);
        last = last.max(r.at_ms);
        groups.entry(r.name).or_insert_with(Vec::new).push(r);
    }
    let mut ranked = Vec::new();
    for (name, group) in groups {
        let mut times: Vec<_> = group.iter().filter_map(|r| r.elapsed_us).collect();
        if times.is_empty() {
            continue;
        }
        times.sort_unstable();
        let failed = group.iter().filter(|r| r.problem).count();
        let total = group.iter().fold(0_u64, |n, r| n.saturating_add(r.up).saturating_add(r.down));
        ranked.push(MethodStats {
            name,
            calls: times.len(),
            failed,
            bytes: total,
            median_us: percentile(&times, 50),
            p95_us: percentile(&times, 95),
            p99_us: percentile(&times, 99),
            failure_pct: 100.0 * failed as f64 / times.len() as f64,
            calls_per_second: times.len() as f64 * 1000.0 / last.saturating_sub(first).max(1000) as f64,
            max_us: times[times.len() - 1],
        });
    }
    ranked.sort_unstable_by_key(|m| (std::cmp::Reverse(m.p95_us), m.name));
    ranked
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
    #[test]
    fn nearest_rank_does_not_drop_the_slowest_small_sample() {
        assert_eq!(percentile(&[1, 2, 3], 95), 3);
        assert_eq!(percentile(&(1..=100).collect::<Vec<_>>(), 95), 95);
    }
}
