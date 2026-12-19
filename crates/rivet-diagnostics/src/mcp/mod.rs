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

    /// Reports truncation so the agent can narrow its next query.
    fn page<T: Serialize>(&self, rows: impl Iterator<Item = T>) -> Value {
        let limit = self.limit.unwrap_or(20);
        let mut rows: Vec<_> = rows.take(limit + 1).collect();
        let truncated = rows.len() > limit;
        rows.truncate(limit);
        json!({"truncated":truncated,"rows":rows})
    }
}

impl Query {
    /// The same range rules apply to observations, charts and rankings.
    fn valid(&self) -> bool {
        match self {
            Self::Overview => true,
            Self::Methods(w) | Self::Samples(w) => w.valid(),
            Self::Events(f) => f.window().valid() && f.name.as_ref().is_none_or(|s| s.len() <= 256),
        }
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
            Self::Methods(w) => {
                w.page(rank_methods(c.records.iter().filter(|r| r.source == Source::Http && w.includes(r.at_ms))).into_iter())
            }
            Self::Samples(w) => w.page(c.samples.iter().rev().filter(|p| w.includes(p.at_ms))),
            Self::Events(f) => {
                let w = f.window();
                w.page(c.records.iter().rev().filter(|r| {
                    w.includes(r.at_ms)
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
        Window { from_ms: self.from_ms, to_ms: self.to_ms, limit: self.limit }
    }
}

#[tool_handler(router = self.tools)]
impl ServerHandler for Diagnostics {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("rivet-diagnostics", env!("CARGO_PKG_VERSION")))
            .with_instructions("Start with overview. Times are milliseconds since launch. Process arrays contain client, server and proxy in order. Missing samples are null. The live history rolls over even when Rune is frozen.")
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
            Ok(value) => CallToolResult::structured(value),
            Err(_) => CallToolResult::structured_error(
                json!({"error":"Cannot reach Diagnostics. Run make dev/diagnostics and check RIVET_PROXY_PORT."}),
            ),
        }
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

    #[test]
    fn invalid_queries_never_read_a_snapshot() {
        for input in [json!({"limit":0}), json!({"limit":51}), json!({"from_ms":4,"to_ms":3}), json!({"name":"a".repeat(257)})] {
            assert!(!Query::Events(serde_json::from_value(input).unwrap()).valid());
        }
        assert!(serde_json::from_value::<Filter>(json!({"unknown":1})).is_err());
    }
}
