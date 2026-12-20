//! Lock-free latency histogram and report formatting for `rivet-load`.
//!
//! Uses a fixed-size log-linear bucket array of `AtomicU64` counters so 10,000 concurrent gateway
//! tasks can record delivery latencies without locking or allocating.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

/// Base bucket resolution in microseconds (`100 us = 0.1 ms`).
const UNIT_US: u64 = 100;

/// Number of exact linear base buckets covering `0 .. 6.4 ms`.
const BASE_BUCKETS: usize = 64;

/// Number of power-of-two octaves above the base range (`6.4 ms .. ~419 s`).
const OCTAVES: usize = 16;

/// Linear sub-buckets per octave (`<= 3.125%` relative bucket width).
const SLOTS_PER_OCTAVE: usize = 32;

/// Total bucket count: base linear buckets + octave buckets + 1 overflow bucket.
const TOTAL_BUCKETS: usize = BASE_BUCKETS + OCTAVES * SLOTS_PER_OCTAVE + 1;

/// Lock-free log-linear latency histogram storing durations in microseconds.
#[derive(Debug)]
pub struct LatencyHistogram {
    /// Observation counts per bucket; only the single matching bucket is incremented per sample.
    buckets: [AtomicU64; TOTAL_BUCKETS],
    /// Total samples recorded across all buckets.
    count: AtomicU64,
    /// Smallest latency observed in microseconds (`u64::MAX` while empty).
    min_us: AtomicU64,
    /// Largest latency observed in microseconds.
    max_us: AtomicU64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyHistogram {
    /// Creates an empty histogram.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            count: AtomicU64::new(0),
            min_us: AtomicU64::new(u64::MAX),
            max_us: AtomicU64::new(0),
        }
    }

    /// Records one latency sample in microseconds.
    pub fn record_micros(&self, micros: u64) {
        let index = bucket_index(micros);
        self.buckets[index].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.min_us.fetch_min(micros, Ordering::Relaxed);
        self.max_us.fetch_max(micros, Ordering::Relaxed);
    }

    /// Returns total recorded samples.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// Summarizes recorded latencies into millisecond percentiles.
    #[must_use]
    pub fn summary(&self) -> LatencySummary {
        let total = self.count.load(Ordering::Relaxed);
        if total == 0 {
            return LatencySummary::default();
        }
        let counts: [u64; TOTAL_BUCKETS] = std::array::from_fn(|i| self.buckets[i].load(Ordering::Relaxed));
        let min_us = self.min_us.load(Ordering::Relaxed);
        let max_us = self.max_us.load(Ordering::Relaxed);
        LatencySummary {
            min_ms: micros_to_ms(min_us),
            p50_ms: micros_to_ms(percentile_us(&counts, total, 0.50, max_us)),
            p95_ms: micros_to_ms(percentile_us(&counts, total, 0.95, max_us)),
            p99_ms: micros_to_ms(percentile_us(&counts, total, 0.99, max_us)),
            p99_9_ms: micros_to_ms(percentile_us(&counts, total, 0.999, max_us)),
            max_ms: micros_to_ms(max_us),
        }
    }
}

/// Maps a latency in microseconds to its bucket index in `0..TOTAL_BUCKETS`.
fn bucket_index(micros: u64) -> usize {
    let units = micros / UNIT_US;
    if units < BASE_BUCKETS as u64 {
        return usize::try_from(units).unwrap_or(0);
    }
    let leading = 63 - units.leading_zeros();
    // Since `units >= 64`, `leading >= 6`, so `octave >= 1`.
    let octave = usize::try_from(leading - 5).unwrap_or(OCTAVES + 1);
    if octave > OCTAVES {
        return TOTAL_BUCKETS - 1;
    }
    let slot = usize::try_from((units >> octave) - SLOTS_PER_OCTAVE as u64).unwrap_or(0);
    BASE_BUCKETS + (octave - 1) * SLOTS_PER_OCTAVE + slot.min(SLOTS_PER_OCTAVE - 1)
}

/// Returns the upper bound in microseconds represented by bucket `index`, clamped to `max_us`.
fn bucket_upper_us(index: usize, max_us: u64) -> u64 {
    if index < BASE_BUCKETS {
        return (((index as u64) + 1) * UNIT_US).min(max_us);
    }
    if index >= TOTAL_BUCKETS - 1 {
        return max_us;
    }
    let rel = index - BASE_BUCKETS;
    let octave = (rel / SLOTS_PER_OCTAVE) + 1;
    let slot = (rel % SLOTS_PER_OCTAVE) as u64;
    let units = (SLOTS_PER_OCTAVE as u64 + slot + 1) << octave;
    units.saturating_mul(UNIT_US).min(max_us)
}

/// Computes the nearest-rank percentile in microseconds from `counts`, clamped to `max_us`.
fn percentile_us(counts: &[u64; TOTAL_BUCKETS], total: u64, quantile: f64, max_us: u64) -> u64 {
    let rank = ((total as f64) * quantile).ceil().max(1.0) as u64;
    let mut seen: u64 = 0;
    for (idx, &c) in counts.iter().enumerate() {
        seen = seen.saturating_add(c);
        if seen >= rank {
            return bucket_upper_us(idx, max_us);
        }
    }
    max_us
}

/// Converts whole microseconds to milliseconds rounded to 3 decimal places.
fn micros_to_ms(micros: u64) -> f64 {
    ((micros as f64) / 1_000.0 * 1_000.0).round() / 1_000.0
}

/// Delivery latency summary in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct LatencySummary {
    /// Minimum observed delivery latency in milliseconds.
    pub min_ms: f64,
    /// Median (50th percentile) delivery latency in milliseconds.
    pub p50_ms: f64,
    /// 95th percentile delivery latency in milliseconds.
    pub p95_ms: f64,
    /// 99th percentile delivery latency in milliseconds.
    pub p99_ms: f64,
    /// 99.9th percentile delivery latency in milliseconds.
    pub p99_9_ms: f64,
    /// Maximum observed delivery latency in milliseconds.
    pub max_ms: f64,
}

/// Final summary printed by `rivet-load` as text, JSON, or both.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Report {
    /// Target server base URL (without credentials).
    pub server: String,
    /// Number of gateway connections requested by the user.
    pub connections_requested: usize,
    /// Number of gateway connections that reached `Ready`.
    pub connections_opened: usize,
    /// Number of gateway connection attempts that failed to connect or say `Hello`.
    pub connect_errors: u64,
    /// Measured posting window length in seconds.
    pub duration_secs: f64,
    /// Number of `messages.post` calls that returned `200 OK`.
    pub messages_posted: u64,
    /// Number of `messages.post` calls that failed.
    pub post_errors: u64,
    /// Effective posted messages per second over the measurement window.
    pub messages_per_sec: f64,
    /// Total event deliveries expected (`messages_posted * connections_opened`).
    pub deliveries_expected: u64,
    /// Total event deliveries received across all open gateways.
    pub deliveries_received: u64,
    /// Effective event deliveries per second over the measurement window.
    pub deliveries_per_sec: f64,
    /// Number of unexpected gateway disconnects or protocol errors during the run.
    pub gateway_errors: u64,
    /// Sum of connect, post, and gateway errors.
    pub errors_total: u64,
    /// End-to-end delivery latency percentiles in milliseconds.
    pub delivery_latency: LatencySummary,
}

impl Report {
    /// Formats this report as concise, human-readable text.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut out = String::with_capacity(512);
        let _ = writeln!(out, "Rivet load test report");
        let _ = writeln!(out, "  server:               {}", self.server);
        let _ = writeln!(
            out,
            "  connections:          {}/{} opened ({} connect errors)",
            self.connections_opened, self.connections_requested, self.connect_errors
        );
        let _ = writeln!(out, "  duration:             {:.2} s", self.duration_secs);
        let _ = writeln!(
            out,
            "  messages posted:      {} ({:.2} msg/s, {} post errors)",
            self.messages_posted, self.messages_per_sec, self.post_errors
        );
        let _ = writeln!(
            out,
            "  deliveries received:  {}/{} ({:.2} deliveries/s)",
            self.deliveries_received, self.deliveries_expected, self.deliveries_per_sec
        );
        let _ = writeln!(out, "  errors total:         {} (gateway errors: {})", self.errors_total, self.gateway_errors);
        let _ = writeln!(
            out,
            "  delivery latency ms:  min={:.2} p50={:.2} p95={:.2} p99={:.2} p99.9={:.2} max={:.2}",
            self.delivery_latency.min_ms,
            self.delivery_latency.p50_ms,
            self.delivery_latency.p95_ms,
            self.delivery_latency.p99_ms,
            self.delivery_latency.p99_9_ms,
            self.delivery_latency.max_ms
        );
        out
    }

    /// Serializes this report as pretty-printed JSON.
    ///
    /// # Errors
    ///
    /// Returns a `serde_json::Error` if serialization fails.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

#[cfg(test)]
mod tests {
    //! Unit tests for bucket indexing, percentile accuracy, and report serialization.

    use super::*;

    /// Verifies histogram percentile estimates stay within bucket precision across wide ranges.
    #[test]
    fn histogram_computes_percentiles_accurately() {
        let hist = LatencyHistogram::new();
        for ms in 1..=100 {
            hist.record_micros(ms * 1_000);
        }
        assert_eq!(hist.count(), 100);
        let s = hist.summary();
        assert!((s.min_ms - 1.0).abs() < 0.01);
        assert!((s.max_ms - 100.0).abs() < 0.01);
        assert!(s.p50_ms >= 49.0 && s.p50_ms <= 53.0, "unexpected p50: {}", s.p50_ms);
        assert!(s.p95_ms >= 94.0 && s.p95_ms <= 100.0, "unexpected p95: {}", s.p95_ms);
        assert!(s.p99_ms >= 98.0 && s.p99_ms <= 100.0, "unexpected p99: {}", s.p99_ms);
    }

    /// Verifies sub-6.4 ms linear buckets never report percentiles above the measured maximum.
    #[test]
    fn sub_linear_percentiles_never_exceed_max() {
        let single = LatencyHistogram::new();
        single.record_micros(1);
        let s = single.summary();
        assert!((s.min_ms - 0.001).abs() < 1e-6);
        assert!((s.p50_ms - 0.001).abs() < 1e-6);
        assert!((s.p95_ms - 0.001).abs() < 1e-6);
        assert!((s.p99_ms - 0.001).abs() < 1e-6);
        assert!((s.p99_9_ms - 0.001).abs() < 1e-6);
        assert!((s.max_ms - 0.001).abs() < 1e-6);

        let fast = LatencyHistogram::new();
        for us in [250_u64, 1_200, 2_250, 3_800, 5_120] {
            fast.record_micros(us);
        }
        let f = fast.summary();
        assert!(f.min_ms <= f.p50_ms);
        assert!(f.p50_ms <= f.p95_ms);
        assert!(f.p95_ms <= f.p99_ms);
        assert!(f.p99_ms <= f.p99_9_ms);
        assert!(f.p99_9_ms <= f.max_ms, "p99.9 ({}) exceeded max ({})", f.p99_9_ms, f.max_ms);
        assert!((f.max_ms - 5.120).abs() < 1e-6);
    }

    /// Verifies both text and JSON report renderers include latency percentiles, rates, and errors.
    #[test]
    fn report_renders_text_and_valid_json() {
        let report = Report {
            server: "http://127.0.0.1:7400/".into(),
            connections_requested: 100,
            connections_opened: 100,
            connect_errors: 0,
            duration_secs: 10.0,
            messages_posted: 100,
            post_errors: 1,
            messages_per_sec: 10.0,
            deliveries_expected: 10_000,
            deliveries_received: 9_990,
            deliveries_per_sec: 999.0,
            gateway_errors: 2,
            errors_total: 3,
            delivery_latency: LatencySummary { min_ms: 1.2, p50_ms: 4.5, p95_ms: 12.0, p99_ms: 25.0, p99_9_ms: 40.0, max_ms: 55.0 },
        };
        let text = report.to_text();
        assert!(text.contains("100/100 opened"));
        assert!(text.contains("p99=25.00"));
        assert!(text.contains("errors total:         3"));

        let json = report.to_json().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["messages_posted"], 100);
        assert_eq!(parsed["errors_total"], 3);
        assert_eq!(parsed["delivery_latency"]["p99_ms"], 25.0);
    }
}
