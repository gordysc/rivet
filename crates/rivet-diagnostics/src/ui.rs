//! Rune console for comparing process samples, traffic, slow calls and both log streams.

use std::sync::mpsc::{self, Receiver};

use rivet::preferences::ThemeId;
use rivet::ui::widgets;
use rivet::{icons, theme};
use rune::{Color, Cx, El, FileDialogOptions, TextEdit, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{Kit, LineChart, TextInput};

mod tools;
use crate::capture::{Capture, Details, MethodStats, Monitor, Record, Source, rank_methods};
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
    /// Absent in headless scenes.
    pub monitor: Option<Monitor>,
    /// Inclusive interval chosen by dragging a chart.
    pub range: Option<(u64, u64)>,
    /// Baseline retained across imports, resume and clear.
    pub baseline: Option<Capture>,
    /// Background file import, bounded and checked before display.
    pub import: Option<Receiver<Option<Capture>>>,
    /// Last immutable copy available to agents.
    pub pinned: Option<u64>,
    /// Rule editor, applied only by explicit local action.
    pub custom: TextEdit,
    /// Active simulation label, independent of the inspected capture.
    pub condition: &'static str,
    /// Selected operation for the waterfall.
    pub trace: Option<u64>,
    /// A custom bookmark name stays in this window only.
    pub bookmark: TextEdit,
    /// Local names indexed by record. Exports retain only the marker and time.
    pub names: std::collections::BTreeMap<u64, String>,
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
        if let Some(rx) = &self.import
            && let Ok(result) = rx.try_recv()
        {
            self.import = None;
            if let Some(c) = result {
                self.load(c);
                self.names.clear();
                self.pin();
                self.notice = "Opened capture";
            } else {
                self.notice = "Cannot open this capture. Check the file.";
            }
            return true;
        }
        let changed = !self.frozen
            && (self.data.count != data.count
                || self.data.active != data.active
                || data.active > 0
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
        let data = self.visible();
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
            "Actions" => r.kind == "Action",
            "Rendering" => matches!(r.kind, "Frame" | "Presentation") || r.name == "window stalled",
            "Incidents" => r.incident,
            "Bookmarks" => r.kind == "Bookmark",
            "Slowest" => r.source == Source::Http,
            _ => true,
        };
        if !include || self.range.is_some_and(|(a, b)| !(a..=b).contains(&r.at_ms)) {
            return false;
        }
        query.split_whitespace().all(|query| {
            if let Some(min) = query.strip_prefix("ms>=") {
                return min.parse::<f64>().is_ok_and(|v| r.elapsed_us.is_some_and(|us| us as f64 >= v * 1000.0));
            }
            if let Some(digit) = query.strip_suffix("xx") {
                return digit.parse::<u16>().is_ok_and(|d| r.status.is_some_and(|n| n / 100 == d));
            }
            if let Some((lo, hi)) = query.split_once("..") {
                return lo
                    .parse::<u16>()
                    .ok()
                    .zip(hi.parse::<u16>().ok())
                    .is_some_and(|(a, b)| r.status.is_some_and(|n| (a..=b).contains(&n)));
            }
            if let Some(exchange) = query.strip_prefix('#') {
                return r.connection.is_some_and(|id| Ok(id) == exchange.parse());
            }
            if let Some(time) = query.strip_prefix('@') {
                return time.parse::<u64>().is_ok_and(|ms| r.at_ms.abs_diff(ms) <= 2000);
            }
            self.names.get(&r.id).is_some_and(|v| v.to_ascii_lowercase().contains(query))
                || r.name.to_ascii_lowercase().contains(query)
                || r.kind.to_ascii_lowercase().contains(query)
                || r.status.is_some_and(|v| v.to_string().contains(query))
        })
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

/// The server reports whole milliseconds, even for responses faster than one millisecond.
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
    let selected = s.range.map(|(a, b)| s.data.range(a, b));
    let shown = selected.as_ref().unwrap_or(&s.data);
    let mut charts = row().w_full().gap(12.0);
    for index in 0..3 {
        charts = charts.child(chart(k, s, shown, index, cx).w((width - 60.0) / 3.0));
    }
    let main = row()
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(12.0)
        .child(timeline(k, s, shown).grow(1.0).min_w(0.0))
        .child(panel(k).w(272.0).h_full().child(widgets::scroll(k, "inspector", inspector(k, s, shown))));
    let root = col()
        .key("console")
        .w_full()
        .h_full()
        .padding(18.0)
        .gap(12.0)
        .fill(k.c.page)
        .child(header(k, s))
        .child(tools::toolbar(k, s))
        .child(charts)
        .child(main)
        .child(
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
        .child(text(format!(":{}  →  :{}", s.settings.port, s.settings.server.port())).font(k.ty.mono).color(k.c.text_muted))
        .child(space())
        .child(muted(
            k,
            format!("{} in flight   ·   {} {}", s.data.active, s.data.sockets, if s.data.sockets == 1 { "socket" } else { "sockets" }),
        ))
        .child(
            widgets::secondary(k, if s.frozen { "Resume" } else { "Freeze" }, |s: &mut Console| {
                s.frozen = !s.frozen;
                if !s.frozen {
                    s.reset_view();
                    if let Some(m) = &s.monitor {
                        s.data = m.snapshot();
                    }
                }
            })
            .key("freeze"),
        )
        .child(widgets::primary(k, if s.range.is_some() { "Export range" } else { "Export JSON" }, Console::save).key("export"))
}

/// Lines share a cursor so a CPU spike can be compared with the traffic that caused it.
fn chart(k: &Kit, s: &Console, shown: &Capture, index: usize, cx: &Cx<Console>) -> El {
    let points = &shown.samples;
    let title = ["CPU usage", "Resident memory", "Traffic / second"][index];
    let a = k.c.text_accent;
    let b = theme::tokens(k).present;
    let mut chart = LineChart::new(title)
        .label(title)
        .height(90.0)
        .max_x_labels(4)
        .labels(points.iter().map(|p| format!("{}s", p.at_ms / 1000)))
        .hovered(s.hover);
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
    // Read the actual plot because the width of the y-axis labels varies between charts.
    let plot = cx.layout(&format!("{title}-plot"));
    let count = points.len();
    panel(k)
        .key(format!("plot-{index}"))
        .padding(14.0)
        .gap(10.0)
        .child(row().w_full().center_y().child(text(title).font(k.ty.ui_medium)).child(space()).child(numbers))
        .child(
            chart
                .build(k)
                .key(format!("range-{index}"))
                .on_pointer_move_local(move |s: &mut Console, p, _| {
                    s.hover = plot.and_then(|[x, y, w, h]| {
                        (count > 0 && w > 0.0 && (x..x + w).contains(&p.window_x) && (y..y + h).contains(&p.window_y))
                            .then(|| (((p.window_x - x) / w * count as f32) as usize).min(count - 1))
                    });
                })
                .on_hover_change(|s: &mut Console, entered, _| {
                    if !entered {
                        s.hover = None
                    }
                })
                .on_drag(move |s: &mut Console, drag, _| {
                    if drag.phase == rune::Phase::Up
                        && !drag.cancelled()
                        && drag.dx.abs() > 3.0
                        && let Some([x, _, w, _]) = plot
                    {
                        let end = drag.window[0] - x;
                        s.zoom(end - drag.dx, end, w);
                    }
                }),
        )
}

/// Search, tabs, and a page of observations or latency aggregates.
fn timeline(k: &Kit, s: &Console, shown: &Capture) -> El {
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
            .placeholder("Filter · ms>=50  4xx")
            .width(Some(158.0))
            .on_edit(|s: &mut Console| {
                s.page = 0;
                &mut s.query
            })
            .build(k)
            .key("filter"),
    );
    let mut table = panel(k).h_full().child(filters).child(tools::tabs(k, s));
    if let Some(view) = tools::report(k, s, shown) {
        return table.child(view.grow(1.0).min_h(0.0));
    }
    let query = s.query.text.trim().to_ascii_lowercase();
    let mut rows: Vec<_> = shown.records.iter().rev().filter(|r| s.matches(r, &query)).collect();
    if matches!(s.tab, "Slowest" | "Rendering" | "Actions") {
        rows.sort_by_key(|r| std::cmp::Reverse(r.elapsed_us));
    }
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
    if s.tab == "Incidents" && s.data.incident.is_some() {
        table = table.child(
            widgets::secondary(k, "Open latest incident", |s: &mut Console| {
                if let Some(c) = s.data.incident.clone() {
                    s.load((*c).clone());
                    s.pin();
                }
            })
            .key("open-incident"),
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
    table = table.child(columns(
        k,
        ["Time", "Source", "Action", "Name", "Status", "Size", "Duration"],
        [85.0, 78.0, 76.0, 0.0, 56.0, 92.0, 84.0],
    ));
    let start = (s.page * PAGE).min(rows.len() - 1);
    let end = (start + PAGE).min(rows.len());
    let mut body = col().w_full();
    for &r in &rows[start..end] {
        body = body.child(observation(k, *r, s.names.get(&r.id), s.selected.is_some_and(|v| v.id == r.id)));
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
fn columns<const N: usize>(k: &Kit, names: [&str; N], widths: [f32; N]) -> El {
    let mut line = row().w_full().px(14.0).center_y().h(30.0).fill(k.c.layer_01);
    for (name, width) in names.into_iter().zip(widths) {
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
fn observation(k: &Kit, r: Record, local: Option<&String>, selected: bool) -> El {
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
        .child(text(local.map_or(r.name, String::as_str)).font(k.ty.ui).truncate().grow(1.0).min_w(0.0).color(ink))
        .child(mono(k, status, 56.0).color(ink))
        .child(mono(k, if r.connection.is_some() { bytes(r.up.saturating_add(r.down)) } else { "—".into() }, 92.0))
        .child(mono(k, r.elapsed_us.map_or_else(|| "—".into(), |us| elapsed(&r, us)), 84.0));
    if selected { line.fill(theme::tokens(k).mention) } else { line }
}

/// Orders endpoints by tail latency. Pressing one narrows the HTTP list to its calls.
fn methods(k: &Kit, rows: &[&Record]) -> El {
    let mut body = col().key("ranking").w_full().child(columns(
        k,
        ["p95", "p99", "Calls", "Method", "Failed", "Fail %", "Calls/s", "Traffic", "Median"],
        [76.0, 76.0, 52.0, 0.0, 52.0, 56.0, 64.0, 80.0, 80.0],
    ));
    for MethodStats { p95_us: p95, name, calls, failed, median_us: median, p99_us, failure_pct, calls_per_second, bytes: total, .. } in
        rank_methods(rows.iter().copied())
    {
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
                .child(mono(k, duration(p95), 76.0).color(k.c.text_accent))
                .child(mono(k, duration(p99_us), 76.0))
                .child(mono(k, calls.to_string(), 52.0))
                .child(text(name).font(k.ty.ui).truncate().grow(1.0).min_w(0.0))
                .child(mono(k, failed.to_string(), 52.0))
                .child(mono(k, format!("{failure_pct:.1}"), 56.0).color(if failed > 0 { k.c.danger.fg } else { k.c.text_muted }))
                .child(mono(k, format!("{calls_per_second:.2}"), 64.0))
                .child(mono(k, bytes(total), 80.0))
                .child(mono(k, duration(median), 80.0)),
        );
    }
    widgets::scroll(k, "methods", body)
}

/// One labelled inspector value.
fn detail(k: &Kit, label: &str, value: impl Into<String>) -> El {
    row().w_full().center_y().child(muted(k, label)).child(space()).child(text(value.into()).font(k.ty.mono))
}

/// Shows request timing and socket correlation, or live process and session totals.
fn inspector(k: &Kit, s: &Console, shown: &Capture) -> El {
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
        if let Some(id) = r.trace {
            body = body.child(
                widgets::secondary(k, format!("Trace operation #{id}").as_str(), move |s: &mut Console| {
                    s.trace = Some(id);
                    s.select("Trace");
                    s.frozen = true;
                })
                .key("trace"),
            );
        }
        if let Some(Details::Frame(f)) = r.details {
            for (label, value) in [
                ("Budget", f.budget_us),
                ("Input", f.input_us),
                ("View", f.view_us),
                ("Layout", f.layout_us),
                ("Paint", f.paint_us),
                ("Encode", f.encode_us),
            ] {
                body = body.child(detail(k, label, duration(value)));
            }
            body = body.child(detail(k, "Layout nodes", f.nodes.to_string())).child(detail(k, "Rebuilds", f.rebuilds.to_string()));
            if f.skipped {
                body = body.child(muted(k, "Presentation skipped").key("skipped"));
            }
        }
        if r.problem {
            let problem = match r.status {
                _ if r.kind == "Frame" => "Check the frame budget and stage times.",
                _ if r.kind == "Simulated failure" => "The network rule rejected this call.",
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
        if let Some(id) = s.pinned {
            body = body.child(detail(k, "MCP snapshot", id.to_string()).key("snapshot-id"));
        }
        if s.tab == "Rendering" {
            let summary = shown.summary();
            body = body
                .child(detail(k, "Frames", summary.frames.to_string()))
                .child(detail(k, "Over budget", summary.over_budget.to_string()))
                .child(detail(k, "Skipped", summary.skipped.to_string()));
        }
        body = body.child(text("Session").font(k.ty.body_medium)).child(detail(k, "Uploaded", bytes(s.data.up))).child(detail(
            k,
            "Downloaded",
            bytes(s.data.down),
        ));
    }
    let point = match s.selected {
        Some(r) => shown.samples.iter().rev().find(|p| p.at_ms <= r.at_ms),
        None => s.hover.and_then(|i| shown.samples.get(i)).or_else(|| shown.samples.back()),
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

    /// Compound filter terms intersect on one row.
    #[test]
    fn compound_filters_check_status_and_latency() {
        let s = Console::default();
        let row = Record { name: "messages.post", elapsed_us: Some(42000), status: Some(429), ..Record::default() };
        assert!(s.matches(&row, "messages ms>=42 400..499"));
        assert!(!s.matches(&row, "messages ms>=43 4xx"));
        assert!(!s.matches(&row, "messages 5xx"));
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
}
