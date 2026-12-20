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

/// A request, its server stages and a Rune frame in a shared operation.
pub fn trace(s: &mut Console) {
    traffic(s);
    for (source, kind, name, at_ms, elapsed_us) in [
        (Source::Client, "Dispatch", "messages.post", 89050, None),
        (Source::Client, "Call", "messages.post", 89051, None),
        (Source::Server, "DEBUG", "database begin", 89054, Some(2100)),
        (Source::Server, "DEBUG", "workspace lock", 89093, Some(38750)),
        (Source::Server, "DEBUG", "database commit", 89098, Some(2325)),
        (Source::Server, "Answer", "messages.post", 89099, Some(47000)),
        (Source::Http, "POST", "messages.post", 89101, Some(49520)),
        (Source::Client, "Answer", "messages.post", 89102, Some(50720)),
        (Source::Client, "DEBUG", "desktop callback", 89104, Some(1300)),
        (Source::Client, "Action", "messages.post", 89104, Some(54000)),
        (Source::Client, "Link", "frame link", 89125, None),
    ] {
        s.data.push(Record {
            trace: Some(47),
            source,
            kind,
            name,
            at_ms,
            elapsed_us,
            frame_id: (kind == "Link").then_some(7),
            ..Record::default()
        });
    }
    s.data.push(Record {
        source: Source::Client,
        kind: "Frame",
        name: "Thread",
        elapsed_us: Some(21200),
        problem: true,
        at_ms: 89125,
        frame_id: Some(7),
        details: Some(crate::capture::Details::Frame(crate::capture::Frame {
            input_us: 930,
            view_us: 4170,
            layout_us: 10840,
            paint_us: 2190,
            encode_us: 1680,
            budget_us: 16667,
            nodes: 2105,
            rebuilds: 204,
            skipped: false,
        })),
        ..Record::default()
    });
    s.trace = Some(47);
    s.frozen = true;
    s.select("Trace");
}

/// A frame that went over budget.
pub fn rendering(s: &mut Console) {
    trace(s);
    s.select("Rendering");
    s.selected = s.data.records.back().copied();
}

/// The preset and custom network controls.
pub fn conditions(s: &mut Console) {
    traffic(s);
    s.select("Conditions");
}

/// One outstanding upload, still waiting for headers.
pub fn pending(s: &mut Console) {
    traffic(s);
    s.data.active = 1;
    s.data.pending.insert(102, Record { at_ms: 88000, connection: Some(102), name: "files.upload", up: 42000, ..Record::default() });
    s.select("In flight");
}

/// A worker and pool report with a running gateway.
pub fn health(s: &mut Console) {
    trace(s);
    s.data.push(Record {
        at_ms: 89126,
        source: Source::Server,
        kind: "Health",
        name: "server health",
        details: Some(crate::capture::Details::Health(crate::capture::Health {
            busy: 3,
            idle: 7,
            capacity: 20,
            acquisitions: 400,
            wait_us: 120000,
            oldest: 250,
            ..Default::default()
        })),
        ..Record::default()
    });
    s.select("Health");
}

/// Two adjacent intervals from the same recording.
pub fn compare(s: &mut Console) {
    traffic(s);
    s.baseline = Some(s.data.range(0, 44000));
    s.range = Some((45000, 89000));
    s.frozen = true;
    s.select("Compare");
}

/// A stall saved independently of live history.
pub fn incidents(s: &mut Console) {
    traffic(s);
    s.data.push(Record { at_ms: 89100, source: Source::Client, kind: "WARN", name: "window stalled", problem: true, ..Record::default() });
    s.select("Incidents");
}

/// A bookmark name is local to this window.
pub fn bookmarks(s: &mut Console) {
    traffic(s);
    s.data.push(Record { at_ms: 89100, source: Source::Proxy, kind: "Bookmark", name: "Bookmark", ..Record::default() });
    s.names.insert(s.data.count, "Before".into());
    s.select("Bookmarks");
}
