//! Local controls and reports. Agents can read snapshots but cannot activate controls.

use std::io::Read;

use super::{Capture, Console, Record, Source, bytes, clock, detail, duration, mono, muted, space};
use crate::conditions::Rule;
use rivet::ui::widgets;
use rune::{El, TextEdit, Tx, col, el, row, text};
use rune_kit::{Kit, TextInput};

/// Caps allocations before parsing a developer-selected file.
const MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Imports only bounded snapshots. Serde maps every label back to the static vocabulary.
fn read_capture(path: &std::path::Path) -> Option<Capture> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let mut c: Capture = serde_json::from_slice(&bytes).ok()?;
    if c.records.len() > crate::capture::LIMIT
        || c.samples.len() > crate::capture::HISTORY
        || c.pending.len() > crate::capture::LIMIT
        || c.records.iter().zip(c.records.iter().skip(1)).any(|(a, b)| a.id >= b.id)
        || c.samples.iter().zip(c.samples.iter().skip(1)).any(|(a, b)| a.at_ms > b.at_ms)
    {
        return None;
    }
    c.now_ms = c.now_ms.max(c.records.back().map_or(0, |r| r.at_ms)).max(c.samples.back().map_or(0, |s| s.at_ms));
    Some(c)
}

impl Console {
    /// Returns the selected time interval independently of the current search.
    pub(crate) fn visible(&self) -> Capture {
        self.range.map_or_else(|| self.data.clone(), |(a, b)| self.data.range(a, b))
    }

    /// Clears navigation when switching data sources.
    pub(super) fn reset_view(&mut self) {
        self.range = None;
        self.query = TextEdit::default();
        self.hover = None;
        self.trace = None;
        self.select("All");
    }

    /// A fixed copy remains on screen until resume.
    pub(super) fn load(&mut self, c: Capture) {
        self.reset_view();
        self.frozen = true;
        self.data = c;
    }

    /// Uses the selected interval for agent comparisons too.
    pub(super) fn pin(&mut self) {
        self.pinned = self.monitor.as_ref().map(|m| m.pin(self.visible()));
    }

    /// Selects whole samples, including both drag endpoints.
    pub(super) fn zoom(&mut self, start: f32, end: f32, width: f32) {
        let c = self.visible();
        if c.samples.len() < 2 || width <= 0.0 {
            return;
        }
        let at = |x: f32| c.samples[((x / width * c.samples.len() as f32) as usize).min(c.samples.len() - 1)].at_ms;
        self.range = Some((at(start.min(end)), at(start.max(end))));
        self.frozen = true;
        self.selected = None;
        self.page = 0;
        self.hover = None;
    }

    /// Opens only a file chosen through the native dialog.
    fn open(&mut self, tx: &mut Tx) {
        if self.import.is_some() {
            return;
        }
        tx.open_file(Default::default(), |s: &mut Self, result, _| match result {
            Ok(Some(path)) => {
                let (send, recv) = std::sync::mpsc::channel();
                s.import = Some(recv);
                s.notice = "Opening…";
                std::thread::spawn(move || {
                    let _ = send.send(read_capture(&path));
                });
            }
            Err(_) => s.notice = "Cannot open the file dialog.",
            Ok(None) => {}
        });
    }

    /// Keeps session IDs, totals and active transfers intact while discarding history.
    fn clear(&mut self) {
        if let Some(m) = &self.monitor {
            let mut c = m.lock();
            c.records.clear();
            c.samples.clear();
            c.incident = None;
            self.data = c.clone();
        } else {
            self.data = Capture::default();
        }
        self.reset_view();
        self.names.clear();
        self.frozen = false;
        self.notice = "History cleared";
    }

    /// Only the marker itself leaves this window. Arbitrary bookmark names stay local.
    fn mark(&mut self) {
        let Some(m) = &self.monitor else { return };
        let mut c = m.lock();
        c.push(Record { at_ms: m.now(), kind: "Bookmark", name: "Bookmark", source: Source::Proxy, ..Record::default() });
        if !self.bookmark.text.trim().is_empty() {
            self.names.insert(c.count, self.bookmark.text.trim().chars().take(48).collect());
            if self.names.len() > 256 {
                self.names.pop_first();
            }
        }
        self.bookmark = TextEdit::default();
        self.notice = "Marked live session";
    }

    /// Applies a validated profile to live traffic only.
    fn apply(&mut self, input: &str) {
        if let Some(rule) = Rule::parse(input) {
            if let Some(m) = &self.monitor {
                m.configure(rule);
            }
            self.condition = rule.label;
            self.notice = "Updated live conditions";
        } else {
            self.notice = "Invalid rule. Check the options.";
        }
    }
}

/// Frequent session actions stay accessible even while the timeline is frozen.
pub(super) fn toolbar(k: &Kit, s: &Console) -> El {
    let mut line = row()
        .key("session-tools")
        .w_full()
        .center_y()
        .gap(6.0)
        .child(widgets::secondary(k, "Open JSON", Console::open).key("open"))
        .child(
            widgets::secondary(k, "Set baseline", |s: &mut Console| {
                s.baseline = Some(s.visible());
                s.pin();
                s.notice = "Baseline saved";
            })
            .key("baseline"),
        )
        .child(widgets::quiet(k, "Clear history", Console::clear).key("clear"));
    if let Some((a, b)) = s.range {
        line = line.child(
            widgets::secondary(k, &format!("{} – {}  ×", clock(a), clock(b)), |s: &mut Console| {
                s.range = None;
                s.page = 0;
                s.hover = None;
            })
            .key("reset-range"),
        );
    } else {
        line = line.child(muted(k, "Drag a chart to select time").key("drag-hint"));
    }
    let condition = if s.condition.is_empty() { "Normal" } else { s.condition };
    line.child(space())
        .child(
            TextInput::new(&s.bookmark)
                .label("Bookmark name")
                .placeholder("Local name")
                .width(Some(112.0))
                .on_edit(|s: &mut Console| &mut s.bookmark)
                .build(k)
                .key("bookmark-name"),
        )
        .child(widgets::secondary(k, "Mark live", Console::mark).key("mark"))
        .child(widgets::secondary(k, &format!("Network · {condition}"), |s: &mut Console| s.select("Conditions")).key("conditions"))
}

/// Secondary tabs keep the record filter wide enough at the minimum window size.
pub(super) fn tabs(k: &Kit, s: &Console) -> El {
    let mut line = row().w_full().px(12.0).h(36.0).center_y().gap(2.0);
    for name in ["Slowest", "In flight", "Actions", "Rendering", "Health", "Incidents", "Compare", "Bookmarks"] {
        let button = row()
            .key(format!("tab-{name}"))
            .role("button")
            .label(name)
            .center()
            .px(8.0)
            .h(28.0)
            .radius(6.0)
            .hover_fill(k.c.layer_02)
            .on_press(move |s: &mut Console| s.select(name))
            .child(text(name).font(k.ty.ui_medium).color(if s.tab == name { k.c.text_accent } else { k.c.text_muted }));
        line = line.child(if s.tab == name { button.fill(k.c.layer_01) } else { button });
    }
    line
}

/// Separates simulation presets from saved data and inspection.
fn conditions(k: &Kit, s: &Console) -> El {
    let mut buttons = row().gap(6.0);
    for label in ["Normal", "Slow", "Unstable", "Offline", "Gateway only"] {
        buttons = buttons.child(widgets::secondary(k, label, move |s: &mut Console| s.apply(label)).key(format!("preset-{label}")));
    }
    col()
        .gap(12.0)
        .w_full()
        .child(text("Live network conditions").font(k.ty.body_medium))
        .child(muted(k, "Changes affect live traffic even when the timeline is frozen. Normal restores forwarding.").wrap())
        .child(buttons)
        .child(muted(k, "Slow adds 250 ms and limits each stream to 128 KiB/s. Unstable fails every fourth request with jitter.").wrap())
        .child(muted(k, "Gateway only disconnects sockets and blocks upgrades. Offline also refuses new HTTP calls.").wrap())
        .child(text("Custom rule").font(k.ty.ui_medium))
        .child(muted(k, "Use ms, jitter, kib, method, every and status. Omit method to match all calls.").wrap())
        .child(
            row()
                .gap(8.0)
                .w_full()
                .child(
                    TextInput::new(&s.custom)
                        .label("Custom rule")
                        .placeholder("method=messages.post ms=300 every=2 status=429")
                        .on_edit(|s: &mut Console| &mut s.custom)
                        .build(k)
                        .grow(1.0)
                        .min_w(0.0)
                        .key("custom"),
                )
                .child(widgets::primary(k, "Apply rule", |s: &mut Console| s.apply(&s.custom.text.clone())).key("apply-rule")),
        )
}

/// Draws relative wall-time intervals. Parent and child spans can overlap.
fn waterfall(k: &Kit, c: &Capture, id: u64) -> El {
    let rows = c.trace(id);
    let start = |r: &Record| r.at_ms.saturating_mul(1000).saturating_sub(r.elapsed_us.unwrap_or_default());
    let first = rows.iter().map(|r| start(r)).min().unwrap_or_default();
    let end = rows.iter().map(|r| r.at_ms.saturating_mul(1000)).max().unwrap_or_default();
    let scale = 260.0 / end.saturating_sub(first).max(1) as f32;
    let mut body = col()
        .w_full()
        .gap(8.0)
        .child(text(format!("Operation #{id}  ·  {}", duration(end.saturating_sub(first)))).font(k.ty.body_medium))
        .child(muted(k, "Observed intervals can overlap. Missing stages may have left the capture."));
    for &r in rows {
        let (source, color) = super::source(k, r.source);
        let width = (r.elapsed_us.unwrap_or_default() as f32 * scale).clamp(3.0, 260.0);
        let offset = ((start(&r) - first) as f32 * scale).min(260.0 - width);
        body = body.child(
            row()
                .key(format!("span-{}", r.id))
                .h(28.0)
                .w_full()
                .center_y()
                .gap(6.0)
                .hover_fill(k.c.layer_01)
                .on_press(move |s: &mut Console| s.selected = Some(r))
                .child(mono(k, source, 68.0))
                .child(text(format!("{} · {}", r.kind, r.name)).truncate().grow(1.0).min_w(0.0).font(k.ty.ui))
                .child(row().w(260.0).child(el().w(offset)).child(el().w(width).h(9.0).radius(3.0).fill(color)))
                .child(mono(k, r.elapsed_us.map_or_else(|| "—".into(), duration), 85.0)),
        );
    }
    body
}

/// Reads the same derived measurements as the health tool.
fn health(k: &Kit, c: &Capture) -> El {
    let s = c.summary();
    let mut body = col().w_full().gap(10.0).child(text("Server and workers").font(k.ty.body_medium));
    if let Some(h) = s.server {
        body = body
            .child(detail(k, "Postgres", format!("{} busy · {} idle · {} max", h.busy, h.idle, h.capacity)))
            .child(detail(k, "Mean acquisition", duration(h.wait_us.checked_div(h.acquisitions).unwrap_or(0))))
            .child(detail(k, "Workspace lock queries ≥ 10 ms", s.slow_locks.to_string()))
            .child(detail(k, "Slow queries", s.slow_queries.to_string()))
            .child(detail(k, "Workers", format!("{} failures · oldest due {} ms", h.failures, h.oldest)))
            .child(detail(k, "Slow connections dropped", h.dropped.to_string()));
        if !h.failing.is_empty() {
            body = body.child(detail(k, "Most failures", h.failing).key("failing-worker"));
        }
        if !h.delayed.is_empty() {
            body = body.child(detail(k, "Oldest due work", h.delayed).key("delayed-worker"));
        }
        if let Some([up, down]) = s.rates {
            body = body.child(detail(k, "Events per second", format!("{up:.1} published · {down:.1} delivered")));
        }
    } else {
        body = body.child(muted(k, "No server samples in this interval.").key("no-health"));
    }
    body = body
        .child(text("Gateway").font(k.ty.body_medium))
        .child(detail(k, "Retries / replayed / reloads", format!("{} / {} / {}", s.reconnects, s.replayed, s.reloads)))
        .child(detail(k, "Last recovery", s.recovery_ms.map_or_else(|| "—".into(), |v| format!("{v} ms"))))
        .child(detail(k, "Recent ping times", s.rtt_us.iter().rev().take(5).map(|v| duration(*v)).collect::<Vec<_>>().join(" · ")))
        .child(text("Rendering and retention").font(k.ty.body_medium))
        .child(detail(
            k,
            "Frame attempts",
            format!("{} · {} over budget · {} skipped · {} late", s.frames, s.over_budget, s.skipped, s.late),
        ));
    for (label, slowest) in [("Slowest action", s.slowest_action), ("Slowest view", s.slowest_view)] {
        if let Some((name, us)) = slowest {
            body = body.child(detail(k, label, format!("{name} · {}", duration(us))).key(label));
        }
    }
    for (i, name) in ["Client", "Server", "Proxy"].iter().enumerate() {
        if let (Some(a), Some(b)) = (s.memory[0][i], s.memory[1][i]) {
            body = body.child(detail(k, name, format!("{} → {}", bytes(a), bytes(b))));
        }
    }
    if let Some([a, b]) = s.caches {
        for (i, label) in ["Timelines", "Threads", "Confirmed messages", "Loaded lists", "Canvases"].iter().enumerate() {
            body = body.child(detail(k, label, format!("{} → {}", a[i], b[i])));
        }
    }
    body
}

/// Replaces the ordinary record table when the selected report needs different columns.
pub(super) fn report(k: &Kit, s: &Console, c: &Capture) -> Option<El> {
    let mut body = col().w_full().padding(14.0).gap(9.0);
    match s.tab {
        "Health" => body = body.child(health(k, c)),
        "Conditions" => body = body.child(conditions(k, s)),
        "Trace" => body = body.child(waterfall(k, c, s.trace?)),
        "In flight" => {
            body = body.child(text("Outstanding requests").font(k.ty.body_medium));
            if c.pending.is_empty() {
                body = body.child(muted(k, "No requests in flight.").key("no-pending"));
            }
            for r in c.outstanding() {
                let id = r.connection.unwrap_or_default();
                let state = r.status.map_or_else(|| "Waiting for headers".into(), |v| format!("{v} · reading body"));
                body = body.child(
                    row()
                        .key(format!("pending-{id}"))
                        .w_full()
                        .h(30.0)
                        .center_y()
                        .gap(10.0)
                        .child(mono(k, format!("#{id}"), 60.0))
                        .child(text(r.name).font(k.ty.ui).truncate().grow(1.0).min_w(0.0))
                        .child(muted(k, state))
                        .child(mono(k, bytes(r.up.saturating_add(r.down)), 90.0))
                        .child(mono(k, duration(r.elapsed_us.unwrap_or_default()), 90.0)),
                );
            }
        }
        "Compare" => {
            if let Some(base) = &s.baseline {
                body = body.child(text("Baseline → selection").font(k.ty.body_medium));
                let a = base.summary();
                let b = c.summary();
                body = body.child(detail(k, "Frames over budget", format!("{} → {}", a.over_budget, b.over_budget)));
                if let (Some(x), Some(y)) = (a.memory[1][0], b.memory[1][0]) {
                    body = body.child(detail(k, "Client memory", format!("{} → {}", bytes(x), bytes(y))));
                }
                body = body.child(muted(k, "Method · p95 / calls / failures"));
                for pair in c.compare(base) {
                    let describe = |m: Option<crate::capture::MethodStats>| {
                        m.map_or_else(|| "—".into(), |m| format!("{} / {} / {}", duration(m.p95_us), m.calls, m.failed))
                    };
                    body = body.child(
                        detail(k, pair.name, format!("{} → {}", describe(pair.before), describe(pair.after)))
                            .key(format!("compare-{}", pair.name)),
                    );
                }
            } else {
                body = body.child(muted(k, "Select Set baseline, then open another capture or resume recording.").key("no-baseline"));
            }
        }
        _ => return None,
    }
    Some(widgets::scroll(k, &format!("report-{}", s.tab), body))
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The import path rechecks all labels and drops unexpected fields before re-export.
    #[test]
    fn imports_are_bounded_and_content_free() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), br#"{"count":1,"up":0,"down":0,"active":0,"sockets":0,"samples":[],"records":[{"name":"unlisted","kind":"unlisted","extra":"unlisted"}]}"#).unwrap();
        let c = read_capture(file.path()).unwrap();
        assert_eq!(c.records[0].name, "Unknown");
        assert!(!serde_json::to_string(&c).unwrap().contains("unlisted"));
        file.as_file().set_len(MAX_BYTES + 1).unwrap();
        assert!(read_capture(file.path()).is_none());
    }

    /// A saved waterfall preserves links, view labels and frame measurements.
    #[test]
    fn trace_round_trip() {
        let mut s = Console::default();
        crate::demo::trace(&mut s);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), serde_json::to_vec(&s.data).unwrap()).unwrap();
        let c = read_capture(file.path()).unwrap();
        assert_eq!(c.trace(47).len(), s.data.trace(47).len());
        assert_eq!(c.summary().over_budget, 1);
        assert_eq!(c.trace(47).last().unwrap().name, "Thread");
    }
}
