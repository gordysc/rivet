//! A read-only MCP server on standard IO. Each tool reads the live console through a local socket.

mod socket;

use anyhow::Context;
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{CallToolResult, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, ServiceExt, schemars, tool, tool_handler, tool_router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::capture::{Capture, Source, rank_methods};
pub use socket::listen;

/// Starts without a display or a running console. The first tool call connects to the console.
pub async fn serve() -> anyhow::Result<()> {
    let port =
        std::env::var("RIVET_PROXY_PORT").unwrap_or_else(|_| "7410".into()).parse().context("Set RIVET_PROXY_PORT to a port number.")?;
    let server = Diagnostics { port, tools: Diagnostics::tools() };
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|_| anyhow::anyhow!("Cannot initialize MCP. Check the agent configuration."))?;
    running.waiting().await.context("The MCP session stopped unexpectedly. Reconnect the agent.")?;
    Ok(())
}

/// One agent connection. The port selects a console on this machine.
#[derive(Clone)]
struct Diagnostics {
    /// Numeric suffix of the local socket name.
    port: u16,
    /// The only operations available to the agent.
    tools: ToolRouter<Self>,
}

/// Inclusive range on the console's monotonic clock.
#[derive(Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Window {
    /// First millisecond since startup. Defaults to the earliest retained data.
    from_ms: Option<u64>,
    /// Last millisecond since startup. Defaults to now.
    to_ms: Option<u64>,
    /// Maximum result rows, from 1 to 50. Defaults to 20.
    #[schemars(range(min = 1, max = 50))]
    limit: Option<usize>,
    /// Use the immutable snapshot returned by overview or pinned in the console.
    snapshot_id: Option<u64>,
    /// Continue at next_cursor with the same snapshot and filters.
    cursor: Option<usize>,
}

/// Selects matching rows without accepting arbitrary commands, paths or URLs.
#[derive(Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Filter {
    /// Inclusive lower bound in session milliseconds.
    from_ms: Option<u64>,
    /// Inclusive upper bound in session milliseconds.
    to_ms: Option<u64>,
    /// Maximum matching rows, from 1 to 50. Defaults to 20.
    #[schemars(range(min = 1, max = 50))]
    limit: Option<usize>,
    /// Use the immutable snapshot returned by overview or pinned in the console.
    snapshot_id: Option<u64>,
    /// Continue at next_cursor with the same snapshot and filters.
    cursor: Option<usize>,
    /// Lowest matching HTTP status.
    status_min: Option<u16>,
    /// Highest matching HTTP status.
    status_max: Option<u16>,
    /// Limit results to a component.
    source: Option<Source>,
    /// Match a method, frame or fixed log label exactly.
    name: Option<String>,
    /// Exchange number shared by a gateway handshake and its frames.
    connection: Option<u64>,
    /// Only include failures and warnings when true.
    problems_only: Option<bool>,
    /// Minimum duration in microseconds. Excludes rows without a duration.
    min_us: Option<u64>,
}

/// A required ID and pagination over a specific operation or comparison.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
struct Selection {
    /// Operation number for trace or earlier snapshot number for compare.
    id: u64,
    /// Snapshot and time range.
    #[serde(flatten)]
    window: Window,
}

/// These requests are also the entire local socket protocol.
#[derive(Serialize, Deserialize)]
enum Query {
    /// Session state and bounds of both rolling windows.
    Overview,
    /// Per-method latency and error counts.
    Methods(Window),
    /// Recent matching observations.
    Events(Filter),
    /// Process and traffic samples.
    Samples(Window),
    /// Follow a trace ID from desktop dispatch through committed events and the next drawn frame.
    Trace(Selection),
    /// Rank individual HTTP exchanges by total duration, longest first.
    Slowest(Window),
    /// List unfinished exchanges by start time with age, status and transferred bytes.
    InFlight(Window),
    /// Inspect Rune frames and UI stalls, newest first. Stage timings use microseconds.
    Frames(Window),
    /// Read database, worker, gateway, memory and frame statistics.
    Health(Window),
    /// Compare against an earlier snapshot ID. Set snapshot_id for the later capture.
    Compare(Selection),
    /// Find automatic incident triggers. Overview gives the latest incident snapshot ID.
    Incidents(Window),
}

impl Window {
    /// Checks bounds at both ends of the socket.
    fn valid(&self) -> bool {
        self.from_ms.unwrap_or(0) <= self.to_ms.unwrap_or(u64::MAX) && (1..=50).contains(&self.limit.unwrap_or(20))
    }

    /// Includes both endpoints for queries around a specific observation.
    fn includes(&self, ms: u64) -> bool {
        self.from_ms.is_none_or(|start| ms >= start) && self.to_ms.is_none_or(|end| ms <= end)
    }

    /// Applies the same time selection to charts and aggregate reports.
    fn range(&self, c: &Capture) -> Capture {
        c.range(self.from_ms.unwrap_or_default(), self.to_ms.unwrap_or(u64::MAX))
    }

    /// Reports truncation so the agent can narrow its next query.
    fn page<T: Serialize>(&self, rows: impl Iterator<Item = T>) -> Value {
        let limit = self.limit.unwrap_or(20);
        let offset = self.cursor.unwrap_or_default();
        let mut rows: Vec<_> = rows.skip(offset).take(limit + 1).collect();
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        json!({"truncated":truncated,"rows":rows,"next_cursor":truncated.then_some(offset.saturating_add(limit))})
    }
}

impl Query {
    /// The same range rules apply to observations, charts and rankings.
    fn valid(&self) -> bool {
        match self {
            Self::Overview => true,
            Self::Methods(w)
            | Self::Samples(w)
            | Self::Health(w)
            | Self::Slowest(w)
            | Self::Frames(w)
            | Self::InFlight(w)
            | Self::Incidents(w) => w.valid(),
            Self::Trace(q) | Self::Compare(q) => q.window.valid(),
            Self::Events(f) => {
                f.window().valid()
                    && f.status_min.unwrap_or(0) <= f.status_max.unwrap_or(u16::MAX)
                    && f.name.as_ref().is_none_or(|s| s.len() <= 256)
            }
        }
    }

    /// Resolves each snapshot under a short lock before sorting or serializing.
    fn execute(&self, monitor: &crate::capture::Monitor) -> Value {
        let expired = || json!({"error":"Snapshot expired. Use overview to start again."});
        let id = match self {
            Self::Overview => {
                let c = monitor.snapshot();
                let mut answer = self.answer(&c, c.now_ms);
                if let Some(incident) = &c.incident {
                    answer["incident_id"] = json!(monitor.pin((**incident).clone()));
                }
                answer["snapshot_id"] = json!(monitor.pin(c));
                return answer;
            }
            Self::Methods(w)
            | Self::Samples(w)
            | Self::Health(w)
            | Self::Slowest(w)
            | Self::Frames(w)
            | Self::InFlight(w)
            | Self::Incidents(w) => w.snapshot_id,
            Self::Trace(q) | Self::Compare(q) => q.window.snapshot_id,
            Self::Events(f) => f.snapshot_id,
        };
        let c = match id {
            Some(id) => {
                let Some(c) = monitor.pinned(id) else { return expired() };
                c
            }
            None => std::sync::Arc::new(monitor.snapshot()),
        };
        if let Self::Compare(q) = self {
            let Some(base) = monitor.pinned(q.id) else { return expired() };
            let current = q.window.range(&c);
            let mut answer = q.window.page(current.compare(&base).into_iter());
            answer["before"] = json!(base.summary());
            answer["after"] = json!(current.summary());
            return answer;
        }
        self.answer(&c, c.now_ms)
    }

    /// Computes the result from a single snapshot after the monitor releases its lock.
    fn answer(&self, c: &Capture, now: u64) -> Value {
        match self {
            Self::Overview => json!({
                "now_ms":now, "in_flight":c.active, "open_sockets":c.sockets, "uploaded_bytes":c.up, "downloaded_bytes":c.down,
                "observed":c.count, "retained":c.records.len(), "first_event_ms":c.records.front().map(|r| r.at_ms),
                "retained_problems":c.records.iter().filter(|r|r.problem).count(),
                "first_sample_ms":c.samples.front().map(|p|p.at_ms), "latest":c.samples.back(),
            }),
            Self::Trace(q) => q.window.page(c.trace(q.id).into_iter().filter(|r| q.window.includes(r.at_ms))),
            Self::Slowest(w) => {
                let mut rows: Vec<_> = c.records.iter().filter(|r| r.source == Source::Http && w.includes(r.at_ms)).collect();
                rows.sort_by_key(|r| std::cmp::Reverse(r.elapsed_us));
                w.page(rows.into_iter())
            }
            Self::InFlight(w) => w.page(c.outstanding().filter(|r| w.includes(r.at_ms))),
            Self::Frames(w) => w.page(
                c.records
                    .iter()
                    .rev()
                    .filter(|r| w.includes(r.at_ms) && (matches!(r.kind, "Frame" | "Presentation") || r.name == "window stalled")),
            ),
            Self::Health(w) => json!(w.range(c).summary()),
            Self::Incidents(w) => w.page(c.records.iter().rev().filter(|r| w.includes(r.at_ms) && r.incident)),
            Self::Compare(_) => json!({"error":"Comparison requires a baseline."}),
            Self::Methods(w) => {
                w.page(rank_methods(c.records.iter().filter(|r| r.source == Source::Http && w.includes(r.at_ms))).into_iter())
            }
            Self::Samples(w) => w.page(c.samples.iter().rev().filter(|p| w.includes(p.at_ms))),
            Self::Events(f) => {
                let w = f.window();
                w.page(c.records.iter().rev().filter(|r| {
                    w.includes(r.at_ms)
                        && f.status_min.is_none_or(|min| r.status.is_some_and(|s| s >= min))
                        && f.status_max.is_none_or(|max| r.status.is_some_and(|s| s <= max))
                        && f.source.is_none_or(|s| r.source == s)
                        && f.name.as_ref().is_none_or(|n| r.name == n)
                        && f.connection.is_none_or(|id| r.connection == Some(id))
                        && (!f.problems_only.unwrap_or(false) || r.problem)
                        && f.min_us.is_none_or(|min| r.elapsed_us.is_some_and(|v| v >= min))
                }))
            }
        }
    }
}

impl Filter {
    /// Extracts the shared paging options from a flat MCP input schema.
    fn window(&self) -> Window {
        Window { snapshot_id: self.snapshot_id, cursor: self.cursor, from_ms: self.from_ms, to_ms: self.to_ms, limit: self.limit }
    }
}

#[tool_handler(router = self.tools)]
impl ServerHandler for Diagnostics {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("rivet-diagnostics", env!("CARGO_PKG_VERSION")))
            .with_instructions("Start with overview. Times are milliseconds since launch. Process arrays contain client, server and proxy in order. Missing samples are null. Pass snapshot_id from overview with each query for stable results. Resume with next_cursor as cursor. The last eight snapshots are available.")
    }
}

#[tool_router(router = tools)]
impl Diagnostics {
    /// Reads one bounded result. A stopped console leaves the agent free to retry.
    async fn ask(&self, query: Query) -> CallToolResult {
        if !query.valid() {
            return CallToolResult::structured_error(
                json!({"error":"Use an ordered time range, a limit from 1 to 50 and a name up to 256 bytes."}),
            );
        }
        match socket::request(self.port, query).await {
            Ok(value) if value.get("error").is_some() => CallToolResult::structured_error(value),
            Ok(value) => CallToolResult::structured(value),
            Err(_) => CallToolResult::structured_error(
                json!({"error":"Cannot reach Diagnostics. Run make dev/diagnostics and check RIVET_PROXY_PORT."}),
            ),
        }
    }

    /// Follow a trace ID from desktop dispatch through committed events and the next drawn frame.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn trace(&self, Parameters(options): Parameters<Selection>) -> CallToolResult {
        self.ask(Query::Trace(options)).await
    }

    /// Rank individual HTTP exchanges by total duration, longest first.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn slowest(&self, Parameters(options): Parameters<Window>) -> CallToolResult {
        self.ask(Query::Slowest(options)).await
    }

    /// List unfinished exchanges by start time with age, status and transferred bytes.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn in_flight(&self, Parameters(options): Parameters<Window>) -> CallToolResult {
        self.ask(Query::InFlight(options)).await
    }

    /// Inspect Rune frames and UI stalls, newest first. Stage timings use microseconds.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn frames(&self, Parameters(options): Parameters<Window>) -> CallToolResult {
        self.ask(Query::Frames(options)).await
    }

    /// Read database, worker, gateway, memory and frame statistics.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn health(&self, Parameters(options): Parameters<Window>) -> CallToolResult {
        self.ask(Query::Health(options)).await
    }

    /// Compare against an earlier snapshot ID. Set snapshot_id for the later capture.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn compare(&self, Parameters(options): Parameters<Selection>) -> CallToolResult {
        self.ask(Query::Compare(options)).await
    }

    /// Find automatic incident triggers. Overview gives the latest incident snapshot ID.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn incidents(&self, Parameters(options): Parameters<Window>) -> CallToolResult {
        self.ask(Query::Incidents(options)).await
    }

    /// Get live totals, retention bounds, current processes and open connections.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn overview(&self) -> CallToolResult {
        self.ask(Query::Overview).await
    }

    /// Rank HTTP methods by p95 duration. Includes median, maximum, failures, calls and payload bytes. Durations are microseconds.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn methods(&self, Parameters(range): Parameters<Window>) -> CallToolResult {
        self.ask(Query::Methods(range)).await
    }

    /// Find recent HTTP calls, gateway frames and log events, newest first. Use connection to follow a socket.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn events(&self, Parameters(filter): Parameters<Filter>) -> CallToolResult {
        self.ask(Query::Events(filter)).await
    }

    /// Read one-second samples, newest first. CPU is percent of one core. Memory and cumulative disk IO use bytes. Traffic uses bytes per second.
    #[tool(annotations(read_only_hint = true, destructive_hint = false, open_world_hint = false))]
    async fn samples(&self, Parameters(range): Parameters<Window>) -> CallToolResult {
        self.ask(Query::Samples(range)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{Record, Sample};

    #[test]
    fn event_filters_apply_before_the_limit_and_include_both_endpoints() {
        let mut capture = Capture::default();
        for (at_ms, problem, connection) in [(8, true, 3), (9, true, 3), (10, true, 3), (10, false, 3), (10, true, 4), (11, true, 3)] {
            capture.push(Record { at_ms, problem, connection: Some(connection), ..Record::default() });
        }
        let filter = |limit| Filter {
            from_ms: Some(9),
            to_ms: Some(10),
            problems_only: Some(true),
            connection: Some(3),
            limit,
            ..Filter::default()
        };
        let first = Query::Events(filter(Some(1))).answer(&capture, 11);
        assert_eq!(first["rows"][0]["id"], 3);
        assert_eq!(first["truncated"], true);
        let both = Query::Events(filter(None)).answer(&capture, 11);
        assert_eq!(both["rows"].as_array().unwrap().len(), 2);
        assert_eq!(both["rows"][1]["id"], 2);
        assert_eq!(both["truncated"], false);
    }

    #[test]
    fn method_statistics_exclude_client_timings_and_older_exchanges() {
        let mut capture = Capture::default();
        for (at_ms, source, us) in [(0, Source::Http, 300), (1, Source::Client, 200), (2, Source::Http, 100)] {
            capture.push(Record { at_ms, source, name: "workspaces.boot", elapsed_us: Some(us), ..Record::default() });
        }
        let query = Query::Methods(Window { from_ms: Some(1), ..Window::default() });
        let data = query.answer(&capture, 3);
        assert_eq!(data["rows"][0]["calls"], 1);
        assert_eq!(data["rows"][0]["p95_us"], 100);
    }

    #[test]
    fn samples_and_overview_share_the_session_clock() {
        let mut capture = Capture::default();
        for at_ms in [1000, 2000, 3000] {
            capture.sample(Sample { at_ms, ..Sample::default() });
        }
        let overview = Query::Overview.answer(&capture, 3100);
        assert_eq!(overview["first_sample_ms"], 1000);
        assert_eq!(overview["latest"]["at_ms"], 3000);
        let data = Query::Samples(Window { to_ms: Some(2000), limit: Some(1), ..Window::default() }).answer(&capture, 3100);
        assert_eq!(data["rows"][0]["at_ms"], 2000);
        assert_eq!(data["truncated"], true);
    }

    /// Exercises the wire format of every new tool, including the two flattened ID queries.
    #[test]
    fn reports_read_one_immutable_capture() {
        let m = crate::capture::Monitor::new();
        let baseline = m.pin(Capture::default());
        let mut scene = crate::ui::Console::default();
        crate::demo::rendering(&mut scene);
        let id = m.pin(scene.data);
        let query = |name: &str, mut args: Value| {
            args["snapshot_id"] = json!(id);
            let q: Query = serde_json::from_value(json!({(name):args})).unwrap();
            assert!(q.valid());
            q.execute(&m)
        };
        assert_eq!(query("Trace", json!({"id":47}))["rows"][0]["kind"], "Dispatch");
        assert_eq!(query("Compare", json!({"id":baseline}))["after"]["frames"], 1);
        assert_eq!(query("Health", json!({}))["slowest_action"][0], "messages.post");
        assert_eq!(query("Frames", json!({}))["rows"][0]["name"], "Thread");
        assert_eq!(query("Slowest", json!({"limit":1}))["truncated"], true);
        for name in ["Incidents", "InFlight"] {
            assert_eq!(query(name, json!({}))["rows"], json!([]));
        }
    }

    /// Rows with identical timestamps stay reachable after live data is evicted.
    #[test]
    fn stable_cursor_and_expiration() {
        let monitor = crate::capture::Monitor::new();
        for _ in 0..60 {
            monitor.lock().push(Record::default());
        }
        let id = Query::Overview.execute(&monitor)["snapshot_id"].as_u64();
        monitor.lock().records.clear();
        let query = Query::Events(Filter { snapshot_id: id, cursor: Some(50), ..Filter::default() });
        let result = query.execute(&monitor);
        assert_eq!(result["rows"][0]["id"], 10);
        for _ in 0..8 {
            Query::Overview.execute(&monitor);
        }
        assert!(query.execute(&monitor).get("error").is_some());
    }

    #[test]
    fn invalid_queries_never_read_a_snapshot() {
        for input in [json!({"limit":0}), json!({"limit":51}), json!({"from_ms":4,"to_ms":3}), json!({"name":"a".repeat(257)})] {
            assert!(!Query::Events(serde_json::from_value(input).unwrap()).valid());
        }
        assert!(serde_json::from_value::<Filter>(json!({"unknown":1})).is_err());
    }
}
