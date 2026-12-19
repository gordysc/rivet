//! Rune console for comparing process samples, traffic, slow calls and both log streams.

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver};

use rivet::preferences::ThemeId;
use rivet::ui::widgets;
use rivet::{icons, theme};
use rune::{Color, Cx, El, FileDialogOptions, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Kit, LineChart, TextInput};

use crate::capture::{Capture, Record, Source};
use crate::launch::Settings;

/// Limits the number of Rune rows built for a frame.
const PAGE: usize = 64;

/// Available views of the same capture.
const TABS: [&str; 7] = ["All", "HTTP", "Gateway", "Client", "Server", "Problems", "Methods"];

/// State owned exclusively by the window.
#[derive(Default)]
pub struct Console {
    /// Bound endpoints for the connection banner.
    pub settings: Settings,
    /// Last visible capture. The proxy continues while this snapshot is frozen.
    pub data: Capture,
    /// Which tab filters the list.
    pub tab: &'static str,
    /// A pinned observation survives eviction and incoming updates.
    pub selected: Option<Record>,
    /// Holds the current screen still while investigating a spike.
    pub frozen: bool,
    /// Search by name, direction, level or status.
    pub query: TextEdit,
    /// Zero-based page of the filtered list.
    pub page: usize,
    /// Synchronized cursor on all three charts.
    pub hover: Option<usize>,
    /// Background export completion.
    pub export: Option<Receiver<bool>>,
    /// Last file operation result.
    pub notice: &'static str,
}

impl Console {
    /// Updates the screen at most four times a second, even under heavy traffic.
    pub fn refresh(&mut self, data: Capture) -> bool {
        let changed = !self.frozen
            && (self.data.count != data.count
                || self.data.active != data.active
                || self.data.sockets != data.sockets
                || self.data.samples.back().map(|p| p.at_ms) != data.samples.back().map(|p| p.at_ms));
        if changed {
            self.data = data;
        }
        if let Some(rx) = &self.export
            && let Ok(ok) = rx.try_recv()
        {
            self.notice = if ok { "Saved JSON" } else { "Save failed. Try another folder." };
            self.export = None;
            return true;
        }
        changed
    }

    /// Selects a tab and resets the list to its newest rows.
    pub fn select(&mut self, tab: &'static str) {
        self.tab = tab;
        self.selected = None;
        self.page = 0;
    }

    /// Opens the system save dialog. Serialization and disk writes run off the UI thread.
    fn save(&mut self, tx: &mut Tx) {
        if self.export.is_some() {
            return;
        }
        let data = self.data.clone();
        let options = FileDialogOptions { file_name: Some("rivet-diagnostics.json".into()), ..Default::default() };
        tx.save_file(options, move |s: &mut Self, answer, _| {
            let path = match answer {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(_) => {
                    s.notice = "Cannot open the save dialog.";
                    return;
                }
            };
            let (send, receive) = mpsc::channel();
            s.export = Some(receive);
            s.notice = "Saving…";
            std::thread::spawn(move || {
                let ok = serde_json::to_vec_pretty(&data).is_ok_and(|bytes| std::fs::write(path, bytes).is_ok());
                let _ = send.send(ok);
            });
        });
    }

    /// Matches only the same metadata that a developer can see.
    fn matches(&self, r: &Record, query: &str) -> bool {
        let include = match self.tab {
            "HTTP" | "Methods" => r.source == Source::Http,
            "Gateway" => r.source == Source::Gateway,
            "Client" => r.source == Source::Client,
            "Server" => r.source == Source::Server,
            "Problems" => r.problem,
            _ => true,
        };
        if !include {
            return false;
        }
        if let Some(exchange) = query.strip_prefix('#') {
            return r.connection.is_some_and(|id| Ok(id) == exchange.parse());
        }
        if let Some(time) = query.strip_prefix('@') {
            return time.parse::<u64>().is_ok_and(|ms| r.at_ms.abs_diff(ms) <= 2000);
        }
        query.is_empty()
            || r.name.to_ascii_lowercase().contains(query)
            || r.kind.to_ascii_lowercase().contains(query)
            || r.status.is_some_and(|v| v.to_string().contains(query))
    }
}

/// Uses binary units for traffic and resident memory.
fn bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1048576 => format!("{:.1} KiB", n as f64 / 1024.0),
        _ => format!("{:.1} MiB", n as f64 / 1048576.0),
    }
}

/// Times on the shared monotonic clock.
fn clock(ms: u64) -> String {
    format!("{:02}:{:02}.{:03}", ms / 60000, ms / 1000 % 60, ms % 1000)
}

/// Displays submillisecond calls without rounding them down to zero.
fn duration(us: u64) -> String {
    if us < 1000 { format!("{us} µs") } else { format!("{:.1} ms", us as f64 / 1000.0) }
}

/// Tower reports whole milliseconds, even for responses faster than one millisecond.
fn elapsed(r: &Record, us: u64) -> String {
    if r.source == Source::Server && us == 0 { "<1 ms".into() } else { duration(us) }
}

/// Small secondary label.
fn muted(k: &Kit, value: impl Into<String>) -> El {
    text(value.into()).font(k.ty.text_xsmall).color(k.c.text_muted)
}

/// Fixed-width data for aligned columns.
fn mono(k: &Kit, value: impl Into<String>, width: f32) -> El {
    text(value.into()).font(k.ty.mono).w(width).truncate()
}

/// Expands into the available space.
fn space() -> El {
    el().grow(1.0)
}

/// Builds the whole screen from immutable state.
pub fn view(s: &Console, cx: &mut Cx<Console>) -> El {
    let k = &theme::build(ThemeId::Slate, cx.system_dark(), 1.0, false);
    cx.foreground(k.c.text_base);
    cx.focus_ring(2.0, 1.0, k.c.border_focus);
    cx.press_on_return();
    let width = cx.window_size().0;
    let mut charts = row().w_full().gap(12.0);
    for index in 0..3 {
        charts = charts.child(chart(k, s, index).w((width - 60.0) / 3.0));
    }
    let main = row()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(12.0)
        .child(timeline(k, s).grow(1.0).min_w(0.0))
        .child(panel(k).w(272.0).h_full().child(widgets::scroll(k, "inspector", inspector(k, s))));
    let root =
        col().key("console").w_full().h_full().padding(18.0).gap(12.0).fill(k.c.page).child(header(k, s)).child(charts).child(main).child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(icon(&icons::LOCK, 13.0).color(k.c.text_muted))
                .child(muted(k, "Metadata only · No headers, message text or file contents"))
                .child(space())
                .child(muted(k, s.notice))
                .child(muted(k, format!("{} retained  /  {} observed", s.data.records.len(), s.data.count))),
        );
    rune_kit::root(root, vec![])
}

/// The surface behind each graph and table.
fn panel(k: &Kit) -> El {
    col().radius(12.0).border(1.0, k.c.border_weak).fill(k.c.bg_base)
}

/// Endpoint, live state and controls remain visible on every tab.
fn header(k: &Kit, s: &Console) -> El {
    let (label, color) = if s.frozen { ("Frozen", k.c.text_accent) } else { ("Live", theme::tokens(k).present) };
    row()
        .w_full()
        .center_y()
        .gap(12.0)
        .child(icon(&icons::SETTINGS, 23.0).color(k.c.text_accent))
        .child(text("Rivet Diagnostics").font(widgets::TITLE))
        .child(
            row()
                .gap(6.0)
                .center_y()
                .px(9.0)
                .h(24.0)
                .radius(12.0)
                .fill(color.alpha(0.12))
                .child(el().size(7.0, 7.0).radius(4.0).fill(color))
                .child(text(label).font(k.ty.small_medium).color(color)),
        )
        .child(text(format!("127.0.0.1:{}  →  {}", s.settings.port, s.settings.server)).font(k.ty.mono).color(k.c.text_muted))
        .child(space())
        .child(muted(
            k,
            format!("{} in flight   ·   {} {}", s.data.active, s.data.sockets, if s.data.sockets == 1 { "socket" } else { "sockets" }),
        ))
        .child(
            widgets::secondary(k, if s.frozen { "Resume" } else { "Freeze" }, |s: &mut Console| {
                s.frozen = !s.frozen;
                if !s.frozen {
                    s.page = 0;
                }
            })
            .key("freeze"),
        )
        .child(widgets::primary(k, "Export JSON", Console::save).key("export"))
}

/// Lines share a cursor so a CPU spike can be compared with the traffic that caused it.
fn chart(k: &Kit, s: &Console, index: usize) -> El {
    let points = &s.data.samples;
    let title = ["CPU usage", "Resident memory", "Traffic / second"][index];
    let a = k.c.text_accent;
    let b = theme::tokens(k).present;
    let mut chart = LineChart::new(title)
        .label(title)
        .height(90.0)
        .max_x_labels(4)
        .labels(points.iter().map(|p| format!("{}s", p.at_ms / 1000)))
        .hovered(s.hover)
        .on_hover(|s: &mut Console, hover| s.hover = hover);
    let mut numbers = row().gap(12.0).center_y();
    for (i, color) in [a, b].into_iter().enumerate() {
        let values: Vec<_> = points
            .iter()
            .map(|p| match index {
                0 => p.processes[i].map_or(f32::NAN, |v| v.cpu),
                1 => p.processes[i].map_or(f32::NAN, |v| v.memory as f32 / 1048576.0),
                _ => {
                    if i == 0 {
                        p.sent
                    } else {
                        p.received
                    }
                }
            })
            .collect();
        let number = values.last().filter(|v| v.is_finite()).map_or_else(
            || "—".into(),
            |v| match index {
                0 => format!("{v:.1}%"),
                1 => format!("{v:.1} MiB"),
                _ => bytes(*v as u64),
            },
        );
        numbers = numbers.child(text(number).font(TextStyle::new(15.0, 580.0).mono()).color(color));
        chart = chart.series_colored(if index == 2 { ["Upload", "Download"][i] } else { ["Client", "Server"][i] }, values, color);
    }
    let chart = chart.format(move |v| {
        if v.fract().abs() > 0.001 && v < 10.0 {
            return if index == 2 { format!("{v:.1} B") } else { format!("{v:.1}") };
        }
        if index == 2 { bytes(v as u64) } else { format!("{v:.0}") }
    });
    panel(k)
        .key(format!("plot-{index}"))
        .padding(14.0)
        .gap(10.0)
        .child(row().w_full().center_y().child(text(title).font(k.ty.ui_medium)).child(space()).child(numbers))
        .child(chart.build(k))
}

/// Search, tabs, and a page of observations or latency aggregates.
fn timeline(k: &Kit, s: &Console) -> El {
    let mut filters = row().w_full().center_y().px(10.0).h(52.0).gap(2.0);
    for tab in TABS {
        let active = s.tab == tab || s.tab.is_empty() && tab == "All";
        let button = row()
            .key(format!("tab-{tab}"))
            .role("button")
            .label(tab)
            .center()
            .px(10.0)
            .h(29.0)
            .radius(7.0)
            .hover_fill(k.c.layer_02)
            .on_press(move |state: &mut Console| state.select(tab))
            .child(text(tab).font(k.ty.ui_medium).color(if active { k.c.text_accent } else { k.c.text_muted }));
        filters = filters.child(if active { button.fill(theme::tokens(k).mention) } else { button });
    }
    filters = filters.child(space()).child(
        TextInput::new(&s.query)
            .label("Filter records")
            .placeholder("Filter records")
            .width(Some(158.0))
            .on_edit(|s: &mut Console| {
                s.page = 0;
                &mut s.query
            })
            .build(k)
            .key("filter"),
    );
    let query = s.query.text.trim().to_ascii_lowercase();
    let rows: Vec<_> = s.data.records.iter().rev().filter(|r| s.matches(r, &query)).collect();
    let mut table = panel(k).h_full().child(filters);
    if let Some(ms) = query.strip_prefix('@').and_then(|value| value.parse::<u64>().ok()) {
        table = table.child(
            row()
                .key("time-filter")
                .w_full()
                .px(14.0)
                .h(34.0)
                .center_y()
                .child(muted(k, format!("Within 2 seconds of {}", clock(ms))))
                .child(space())
                .child(
                    widgets::quiet(k, "Show all times", |s: &mut Console| {
                        s.query = TextEdit::default();
                        s.page = 0;
                    })
                    .key("all-times"),
                ),
        );
    }
    if rows.is_empty() {
        let (title, hint) = if s.data.records.is_empty() {
            ("Waiting for traffic", format!("Sign in to 127.0.0.1:{} in Rivet.", s.settings.port))
        } else {
            ("No matches", "Change the filter or select another tab.".to_owned())
        };
        return table.child(widgets::empty(k, &icons::SEARCH, title, &hint, None).grow(1.0).min_h(0.0));
    }
    if s.tab == "Methods" {
        return table.child(methods(k, &rows).grow(1.0).min_h(0.0));
    }
    table = table.child(columns(k, ["Time", "Source", "Action", "Name", "Status", "Size", "Duration"]));
    let start = (s.page * PAGE).min(rows.len() - 1);
    let end = (start + PAGE).min(rows.len());
    let mut body = col().w_full();
    for &r in &rows[start..end] {
        body = body.child(observation(k, *r, s.selected.is_some_and(|v| v.id == r.id)));
    }
    let mut footer = row()
        .w_full()
        .px(14.0)
        .h(38.0)
        .center_y()
        .gap(6.0)
        .child(muted(k, format!("{}–{end} of {} matching", start + 1, rows.len())))
        .child(space());
    if start > 0 {
        footer = footer.child(widgets::quiet(k, "Newer", |s: &mut Console| s.page = s.page.saturating_sub(1)).key("newer"));
    }
    if end < rows.len() {
        footer = footer.child(
            widgets::quiet(k, "Older", |s: &mut Console| {
                s.page += 1;
                s.frozen = true;
            })
            .key("older"),
        );
    }
    table.child(widgets::scroll(k, &format!("list-{}-{}", s.tab, s.page), body).grow(1.0).min_h(0.0)).child(footer)
}

/// Widths shared by header labels and their values.
fn columns(k: &Kit, names: [&str; 7]) -> El {
    let mut line = row().w_full().px(14.0).center_y().h(30.0).fill(k.c.layer_01);
    for (name, width) in names.into_iter().zip([85.0, 78.0, 76.0, 0.0, 56.0, 92.0, 84.0]) {
        let title = muted(k, name);
        line = line.child(if width == 0.0 { title.grow(1.0) } else { title.w(width) });
    }
    line
}

/// Reads well without colour, including warnings and gateway direction.
fn source(k: &Kit, value: Source) -> (&'static str, Color) {
    match value {
        Source::Http => ("HTTP", k.c.text_accent),
        Source::Gateway => ("Gateway", theme::tokens(k).present),
        Source::Client => ("Client", k.c.text_base),
        Source::Server => ("Server", k.c.text_base),
        Source::Proxy => ("Proxy", k.c.text_muted),
    }
}

/// A selectable event with both sides of an HTTP call on one line.
fn observation(k: &Kit, r: Record, selected: bool) -> El {
    let (label, color) = source(k, r.source);
    let ink = if r.problem { k.c.danger.fg } else { k.c.text_base };
    let status = r.status.map_or_else(|| if r.problem { "!".into() } else { "—".into() }, |v| v.to_string());
    let line = row()
        .key(format!("record-{}", r.id))
        .w_full()
        .px(14.0)
        .center_y()
        .h(32.0)
        .hover_fill(k.c.layer_02)
        .role("button")
        .label(format!("{label} {} {}", r.kind, r.name))
        .on_press(move |s: &mut Console| s.selected = Some(r))
        .child(mono(k, clock(r.at_ms), 85.0).color(k.c.text_muted))
        .child(text(label).font(k.ty.text_xsmall_medium).w(78.0).color(color))
        .child(mono(k, r.kind, 76.0).color(ink))
        .child(text(r.name).font(k.ty.ui).truncate().grow(1.0).min_w(0.0).color(ink))
        .child(mono(k, status, 56.0).color(ink))
        .child(mono(k, if r.connection.is_some() { bytes(r.up + r.down) } else { "—".into() }, 92.0))
        .child(mono(k, r.elapsed_us.map_or_else(|| "—".into(), |us| elapsed(&r, us)), 84.0));
    if selected { line.fill(theme::tokens(k).mention) } else { line }
}

/// Nearest-rank percentile in a nonempty sorted sample.
fn percentile(sorted: &[u64], percent: usize) -> u64 {
    sorted[(sorted.len() * percent).div_ceil(100) - 1]
}

/// Orders endpoints by tail latency. Pressing one narrows the HTTP list to its calls.
fn methods(k: &Kit, rows: &[&Record]) -> El {
    let mut groups = BTreeMap::new();
    for r in rows {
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
        let total = group.iter().map(|r| r.up + r.down).sum();
        ranked.push((percentile(&times, 95), name, times.len(), failed, percentile(&times, 50), total));
    }
    ranked.sort_unstable_by(|a, b| b.cmp(a));
    let mut body = col().key("ranking").w_full().child(columns(k, ["p95", "Calls", "Failed", "Method", "", "Traffic", "Median"]));
    for (p95, name, calls, failed, median, total) in ranked {
        body = body.child(
            row()
                .key(format!("method-{name}"))
                .w_full()
                .px(14.0)
                .h(35.0)
                .center_y()
                .hover_fill(k.c.layer_02)
                .role("button")
                .label(name)
                .on_press(move |s: &mut Console| {
                    s.select("HTTP");
                    s.query = TextEdit::new(name);
                })
                .child(mono(k, duration(p95), 85.0).color(k.c.text_accent))
                .child(mono(k, calls.to_string(), 78.0))
                .child(mono(k, failed.to_string(), 76.0).color(if failed > 0 { k.c.danger.fg } else { k.c.text_muted }))
                .child(text(name).font(k.ty.ui).truncate().grow(1.0).min_w(0.0))
                .child(mono(k, bytes(total), 92.0))
                .child(mono(k, duration(median), 84.0)),
        );
    }
    widgets::scroll(k, "methods", body)
}

/// One labelled inspector value.
fn detail(k: &Kit, label: &str, value: impl Into<String>) -> El {
    row().w_full().center_y().child(muted(k, label)).child(space()).child(text(value.into()).font(k.ty.mono))
}

/// Shows request timing and socket correlation, or live process and session totals.
fn inspector(k: &Kit, s: &Console) -> El {
    let mut body = col().w_full().padding(16.0).gap(9.0);
    if let Some(r) = s.selected {
        body = body
            .child(
                row()
                    .w_full()
                    .center_y()
                    .child(text(format!("Record #{}", r.id)).font(k.ty.body_medium))
                    .child(space())
                    .child(widgets::icon_button(k, &icons::CLOSE, "Close record", |s: &mut Console| s.selected = None).key("close-record")),
            )
            .child(text(r.name).font(k.ty.body_medium).color(k.c.text_accent).wrap())
            .child(detail(k, source(k, r.source).0, r.kind))
            .child(detail(k, "Observed", clock(r.at_ms)));
        if let Some(id) = r.connection {
            body = body.child(detail(k, "Exchange", format!("#{id}"))).child(detail(k, "Upload", bytes(r.up))).child(detail(
                k,
                "Download",
                bytes(r.down),
            ));
        }
        if let Some(code) = r.status {
            body = body.child(detail(k, "Status", code.to_string()));
        }
        if let Some(seq) = r.seq {
            body = body.child(detail(k, "Sequence", seq.to_string()));
        }
        if let Some(time) = r.headers_us {
            body = body.child(detail(k, "To headers", duration(time)));
        }
        if let Some(time) = r.elapsed_us {
            let label = if r.name == "gateway round trip" { "Round trip" } else { "Total" };
            body = body.child(detail(k, label, elapsed(&r, time)));
        }
        if r.problem {
            let problem = match r.status {
                Some(502) => "Check that the upstream server is running.",
                Some(429) => "The server rate limited this call.",
                Some(401) => "Check the session and workspace.",
                Some(403) => "Check the member's permissions.",
                _ if r.kind == "Partial" => "The response ended early.",
                _ => "Check the surrounding events.",
            };
            body = body.child(text(problem).font(k.ty.ui_medium).color(k.c.danger.fg).wrap());
        }
        body = body.child(
            widgets::secondary(k, "Show events within 2 s", move |s: &mut Console| {
                s.select("All");
                s.frozen = true;
                s.query = TextEdit::new(format!("@{}", r.at_ms));
            })
            .key("nearby"),
        );
        if let Some(id) = r.connection
            && (r.source == Source::Gateway || r.status == Some(101))
        {
            body = body.child(
                widgets::secondary(k, "Follow this socket", move |s: &mut Console| {
                    s.select("All");
                    s.query = TextEdit::new(format!("#{id}"));
                })
                .key("follow"),
            );
        }
    } else {
        body = body.child(text("Session").font(k.ty.body_medium)).child(detail(k, "Uploaded", bytes(s.data.up))).child(detail(
            k,
            "Downloaded",
            bytes(s.data.down),
        ));
    }
    let point = match s.selected {
        Some(r) => s.data.samples.iter().rev().find(|p| p.at_ms <= r.at_ms),
        None => s.hover.and_then(|i| s.data.samples.get(i)).or_else(|| s.data.samples.back()),
    };
    if let Some(p) = point {
        body = body.child(el().h(1.0).w_full().fill(k.c.border_weak)).child(
            row().w_full().center_y().child(text("Processes").font(k.ty.body_medium)).child(space()).child(muted(k, clock(p.at_ms))),
        );
        for (label, process) in ["Client", "Server", "Proxy"].into_iter().zip(p.processes) {
            if let Some(v) = process {
                body = body.child(
                    col()
                        .key(label)
                        .gap(4.0)
                        .w_full()
                        .child(detail(k, label, format!("PID {}", v.pid)))
                        .child(text(format!("{:.1}%   ·   {}", v.cpu, bytes(v.memory))).font(k.ty.mono))
                        .child(muted(k, format!("Read {}   ·   Wrote {}", bytes(v.read), bytes(v.written)))),
                );
            } else {
                body = body.child(detail(k, label, "Unavailable").key(label));
            }
        }
        body = body.child(muted(k, "100% CPU uses one logical core.").wrap());
    } else {
        body = body.child(muted(k, "No process sample at this time.").wrap());
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;

    #[test]
    fn filters_keep_socket_ids_and_time_ranges_separate() {
        let mut s = Console::default();
        demo::traffic(&mut s);
        let record = s.data.records[3];
        assert!(s.matches(&record, "#3"));
        assert!(!s.matches(&record, "#30"));
        assert!(s.matches(&record, "@5043"));
        assert!(!s.matches(&record, "@5044"));
        s.select("Problems");
        assert!(!s.matches(&record, ""));
        assert!(s.data.records.iter().any(|r| s.matches(r, "429")));
    }

    #[test]
    fn frozen_capture_stays_stable_until_resume() {
        let mut s = Console::default();
        demo::inspect(&mut s);
        let before = s.data.count;
        let mut fresh = s.data.clone();
        fresh.push(Record::default());
        assert!(!s.refresh(fresh.clone()));
        assert_eq!(s.data.count, before);
        s.frozen = false;
        assert!(s.refresh(fresh));
        assert_eq!(s.data.count, before + 1);
    }

    #[test]
    fn nearest_rank_does_not_drop_the_slowest_small_sample() {
        assert_eq!(percentile(&[1, 2, 3], 95), 3);
        assert_eq!(percentile(&(1..=100).collect::<Vec<_>>(), 95), 95);
    }
}
