//! Shared reports for the console and the read-only agent interface.

use crate::capture::{Capture, Details, Health, MethodStats, Record, Source, rank_methods};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// A comparison includes methods that appeared or disappeared.
#[derive(Serialize)]
pub struct Comparison {
    /// Allowlisted API label.
    pub name: &'static str,
    /// Earlier observations.
    pub before: Option<MethodStats>,
    /// Current observations.
    pub after: Option<MethodStats>,
}

/// Summarizes the gateway and server over the selected interval.
#[derive(Default, Serialize)]
pub struct Summary {
    /// Last server sample.
    pub server: Option<Health>,
    /// Number of client retries.
    pub reconnects: usize,
    /// Time from the first failed attempt to the latest recovered connection.
    pub recovery_ms: Option<u64>,
    /// Events observed between hello and ready.
    pub replayed: usize,
    /// Requests to reload the workspace.
    pub reloads: usize,
    /// Ping durations, oldest to newest, up to sixty readings.
    pub rtt_us: Vec<u64>,
    /// Operations above the local slow threshold.
    pub slow_locks: usize,
    /// Slowest dispatch through desktop callback.
    pub slowest_action: Option<(&'static str, u64)>,
    /// Slowest drawn view and its CPU time in microseconds.
    pub slowest_view: Option<(&'static str, u64)>,
    /// SQLx slow-statement warnings without query text.
    pub slow_queries: usize,
    /// Presentation timestamps that missed a known target by more than half a refresh.
    pub late: usize,
    /// Drawn and skipped frame attempts.
    pub frames: usize,
    /// Frames that exceeded their refresh interval.
    pub over_budget: usize,
    /// Frames skipped by the host, including occlusion.
    pub skipped: usize,
    /// First and latest object counts in the selected interval.
    pub caches: Option<[[u64; 5]; 2]>,
    /// Client, server and proxy resident memory at the start and end, in bytes.
    pub memory: [[Option<u64>; 3]; 2],
    /// Committed and delivered events per second across sampled counters.
    pub rates: Option<[f64; 2]>,
}

impl Capture {
    /// Materializes a range for export or comparison without changing the data still arriving.
    pub fn range(&self, from: u64, to: u64) -> Self {
        let mut out = self.clone();
        out.incident = None;
        out.records.retain(|r| (from..=to).contains(&r.at_ms));
        out.samples.retain(|s| (from..=to).contains(&s.at_ms));
        out.pending.retain(|_, r| r.at_ms <= to && self.now_ms <= to);
        out.active = out.pending.len();
        out.now_ms = self.now_ms.min(to);
        out
    }

    /// Connects exact operation IDs to committed positions in the same workspace and to Rune frame numbers.
    pub fn trace(&self, id: u64) -> Vec<&Record> {
        let mut commits = Vec::new();
        let mut scope = None;
        for r in self.records.iter().filter(|r| r.trace == Some(id)) {
            if r.kind == "Call" {
                scope = r.scope;
            }
            if r.name == "database commit"
                && let (Some(first), Some(last)) = (r.first_seq, r.seq)
            {
                commits.push(first..=last);
            }
        }
        let linked = |r: &Record| {
            r.trace == Some(id)
                || (!matches!(r.name, "hello" | "ready")
                    && scope.is_some()
                    && scope == r.scope
                    && r.seq.is_some_and(|seq| commits.iter().any(|range| range.contains(&seq))))
        };
        let frames: BTreeSet<_> = self.records.iter().filter(|r| r.kind == "Link" && linked(r)).filter_map(|r| r.frame_id).collect();
        self.records
            .iter()
            .filter(|r| {
                (r.kind != "Link" && linked(r))
                    || (matches!(r.kind, "Frame" | "Presentation") && r.frame_id.is_some_and(|n| frames.contains(&n)))
            })
            .collect()
    }

    /// Returns the current age of each pending exchange, oldest first.
    pub fn outstanding(&self) -> impl Iterator<Item = Record> + '_ {
        self.pending.values().map(|r| Record {
            problem: false,
            elapsed_us: Some(self.now_ms.saturating_sub(r.at_ms).saturating_mul(1000)),
            ..*r
        })
    }

    /// Joins method statistics by name without assuming a fixed method set.
    pub fn compare(&self, baseline: &Self) -> Vec<Comparison> {
        let mut rows = BTreeMap::new();
        for (data, prior) in [(baseline, true), (self, false)] {
            for m in rank_methods(data.records.iter().filter(|r| r.source == Source::Http)) {
                let row = rows.entry(m.name).or_insert(Comparison { name: m.name, before: None, after: None });
                if prior {
                    row.before = Some(m);
                } else {
                    row.after = Some(m);
                }
            }
        }
        rows.into_values().collect()
    }

    /// Computes summaries from retained observations only. Sequence gaps can reflect access restrictions.
    pub fn summary(&self) -> Summary {
        let mut s = Summary::default();
        let mut replay = BTreeSet::new();
        let mut offline = None;
        let mut first = None;
        for r in &self.records {
            match r.name {
                "Slow query" => s.slow_queries += 1,
                "frame deadline missed" => s.late += 1,
                "gateway reconnect" => {
                    s.reconnects += 1;
                    offline.get_or_insert(r.at_ms);
                }
                "hello" => {
                    replay.insert(r.connection);
                }
                "ready" => {
                    replay.remove(&r.connection);
                    if let Some(start) = offline.take() {
                        s.recovery_ms = Some(r.at_ms.saturating_sub(start));
                    }
                }
                "reload" => s.reloads += 1,
                "gateway round trip" => s.rtt_us.extend(r.elapsed_us),
                "workspace lock" if r.elapsed_us.is_some_and(|us| us >= 10_000) => s.slow_locks += 1,
                _ if r.source == Source::Gateway && r.seq.is_some() && replay.contains(&r.connection) => s.replayed += 1,
                _ => {}
            }
            if let Some(us) = r.elapsed_us {
                let slowest = match r.kind {
                    "Action" => Some(&mut s.slowest_action),
                    "Frame" => Some(&mut s.slowest_view),
                    _ => None,
                };
                if let Some(slot) = slowest
                    && slot.is_none_or(|(_, longest)| us > longest)
                {
                    *slot = Some((r.name, us));
                }
            }
            match r.details {
                Some(Details::Health(h)) => {
                    s.server = Some(h);
                    let (at, base) = *first.get_or_insert((r.at_ms, h));
                    let seconds = r.at_ms.saturating_sub(at) as f64 / 1000.0;
                    if seconds > 0.0 {
                        s.rates = Some([
                            h.published.saturating_sub(base.published) as f64 / seconds,
                            h.delivered.saturating_sub(base.delivered) as f64 / seconds,
                        ]);
                    }
                }
                Some(Details::Frame(f)) => {
                    s.frames += 1;
                    s.skipped += usize::from(f.skipped);
                    s.over_budget += usize::from(r.elapsed_us.is_some_and(|us| us > f.budget_us));
                }
                Some(Details::Cache(counts)) => s.caches.get_or_insert([counts; 2])[1] = counts,
                None => {}
            }
        }
        s.rtt_us.drain(..s.rtt_us.len().saturating_sub(60));
        s.memory = [self.samples.front(), self.samples.back()].map(|p| p.map_or([None; 3], |p| p.processes.map(|v| v.map(|v| v.memory))));
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Concurrent calls and equal sequences from a different workspace stay separate.
    #[test]
    fn trace_requires_the_commit_scope_and_frame_link() {
        let mut c = Capture::default();
        for row in [
            Record { kind: "Call", trace: Some(1), scope: Some(9), ..Record::default() },
            Record { name: "database commit", trace: Some(1), first_seq: Some(4), seq: Some(5), ..Record::default() },
            Record { source: Source::Gateway, scope: Some(8), seq: Some(5), ..Record::default() },
            Record { source: Source::Gateway, scope: Some(9), seq: Some(5), ..Record::default() },
            Record { kind: "Link", scope: Some(9), seq: Some(5), frame_id: Some(7), ..Record::default() },
            Record { kind: "Frame", frame_id: Some(7), ..Record::default() },
            Record { kind: "Frame", frame_id: Some(8), ..Record::default() },
        ] {
            c.push(row);
        }
        assert_eq!(c.trace(1).iter().map(|r| r.id).collect::<Vec<_>>(), [1, 2, 4, 6]);
    }

    /// Retries, replay and memory growth are measured independently of time spent idle.
    #[test]
    fn recovery_does_not_treat_skipped_positions_as_lost_events() {
        let mut c = Capture::default();
        for (at_ms, name, seq) in [
            (0, "gateway reconnect", None),
            (100, "gateway reconnect", None),
            (200, "hello", Some(9)),
            (250, "message_posted", Some(14)),
            (300, "ready", Some(19)),
            (400, "message_posted", Some(22)),
        ] {
            c.push(Record { at_ms, source: Source::Gateway, name, seq, connection: Some(2), ..Record::default() });
        }
        let s = c.summary();
        assert_eq!((s.reconnects, s.recovery_ms, s.replayed), (2, Some(300), 1));
        for (at_ms, memory) in [(500, 1), (1500, 70 * 1024 * 1024)] {
            c.sample(crate::capture::Sample {
                at_ms,
                processes: [Some(crate::capture::Usage { pid: 3, memory, ..Default::default() }), None, None],
                ..Default::default()
            });
        }
        assert_eq!(c.incident.unwrap().records.back().unwrap().name, "Memory surge");
    }

    /// Snapshots remain bounded even when every request is slow.
    #[test]
    fn incidents_keep_preceding_history_and_do_not_chain() {
        let mut c = Capture::default();
        for i in 0..3 {
            c.push(Record { elapsed_us: Some(600000), at_ms: i, ..Record::default() });
        }
        let snapshot = c.incident.unwrap();
        assert!(snapshot.incident.is_none());
        assert_eq!(snapshot.records.len(), 3);
    }
}
