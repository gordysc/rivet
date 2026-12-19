//! Deterministic metadata for Rune snapshots. No backend or credentials required.

use crate::capture::{Record, Sample, Source, Usage};
use crate::ui::Console;

/// A busy local session with a retry and correlated resource spikes.
pub fn traffic(s: &mut Console) {
    s.data.sockets = 1;
    for i in 0..90 {
        let t = i as f32;
        let pulse = ((t * 0.21).sin().max(0.0)).powi(7);
        let processes = [0, 1, 2].map(|n| {
            Some(Usage {
                pid: 3024 + n as u32,
                cpu: 2.0 + (t * 1.4 + n as f32).cos() + pulse * (18.0 - n as f32 * 7.0),
                memory: ([148, 88, 44][n as usize] + i / 3 + (pulse * 20.0) as u64) * 1048576,
                read: 8765421,
                written: 98365,
            })
        });
        s.data.sample(Sample {
            at_ms: i * 1000,
            processes,
            sent: 2300.0 + 900.0 * t.sin() + 5000.0 * pulse,
            received: 12000.0 + 3200.0 * t.cos() + 39000.0 * pulse,
        });
        let mut r = Record { at_ms: i * 1000 + 43, ..Record::default() };
        match i % 8 {
            0 => {
                r.source = Source::Client;
                r.kind = "Call";
                r.name = "messages.history";
            }
            1 => {
                r.source = Source::Server;
                r.kind = "DEBUG";
                r.name = "finished processing request";
            }
            2 | 3 => {
                r.source = Source::Gateway;
                r.kind = if i % 8 == 2 { "Send" } else { "Receive" };
                r.connection = Some(3);
                if i % 8 == 2 {
                    r.name = "typing";
                    r.up = 126;
                } else {
                    r.name = "message_posted";
                    r.seq = Some(i + 746);
                    r.down = 798;
                }
            }
            _ => {
                r.connection = Some(i + 4);
                r.kind = "POST";
                r.name = ["messages.history", "messages.post", "workspaces.boot", "search.messages"][i as usize % 4];
                r.problem = i % 19 == 10;
                r.status = Some(if r.problem { 429 } else { 200 });
                r.up = 184;
                r.down = 2410 * (i % 7 + 1);
                r.elapsed_us = Some(3400 + i * (i % 5 + 1) * 109);
                r.headers_us = r.elapsed_us.map(|us| us - 1750);
            }
        }
        s.data.up += r.up;
        s.data.down += r.down;
        s.data.push(r);
    }
}

/// A pinned request and its preceding process sample.
pub fn inspect(s: &mut Console) {
    traffic(s);
    s.selected = Some(s.data.records[87]);
    s.frozen = true;
}
/// Only the unsuccessful requests.
pub fn problems(s: &mut Console) {
    traffic(s);
    s.select("Problems");
}
/// Ranked API latency.
pub fn methods(s: &mut Console) {
    traffic(s);
    s.select("Methods");
}

/// A selected gateway event with its sequence and socket number.
pub fn gateway(s: &mut Console) {
    traffic(s);
    s.select("Gateway");
    s.selected = Some(s.data.records[83]);
}

/// The brief interval surrounding a request.
pub fn nearby(s: &mut Console) {
    traffic(s);
    s.query = rune::TextEdit::new("@87043");
    s.frozen = true;
}
