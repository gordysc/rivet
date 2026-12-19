# Rivet Diagnostics

Use this Rune app to trace a local development session. It runs a reverse proxy between the desktop app and the server.

![A selected HTTP request and its process measurements](assets/diagnostics-dark.png)

## Start a session

Stop any development server on port 7400. Run this command from the repository root.

```sh
make dev/diagnostics
```

The command starts Postgres, Redis, Rivet Server, the proxy and a temporary desktop client.
The client suggests `127.0.0.1:7410`. Keep this address when you sign in.
The proxy forwards requests to `127.0.0.1:7400`.

The client starts signed out and skips saved preferences, account files and the keychain.
Use a development account. Server changes persist in your development database and file store.

Close the client to inspect the last events. Close Diagnostics to stop the proxy and both child processes.
Use `make dev/down` to stop Postgres and Redis.

## Investigate a slow action

1. Repeat the action several times.
2. Select **Freeze**. The proxy continues to forward and record traffic.
3. Open **Methods**. The slowest 95th percentile appears first.
4. Select a method to see its calls. Select a call to compare header time, total time and payload sizes.
5. Select **Show events within 2 s** to see nearby logs and gateway frames.
6. Move the pointer over a chart to compare all three measurements at the same time.
7. Clear the filter and select **Resume** to return to live traffic.

**Problems** shows unsuccessful requests, interrupted responses, gateway failures, warnings and errors.
A **Partial** response keeps the status from its headers, even if the body fails after an HTTP 200.
Select **Follow this socket** on a gateway frame to include its handshake and other frames.
Search for a method, frame name, direction, severity or status. Use `#12` for exchange 12 or `@5000` for events within two seconds of startup time 5 s.

![HTTP methods ranked by their 95th percentile duration](assets/diagnostics-light.png)

## Connect an agent

Run `cargo build --locked -p rivet-diagnostics`. Configure your MCP client to run the executable with `--mcp` over standard input and output.
Replace the example path with the absolute path to your build. On Windows, include the `.exe` extension.

```json
{
  "mcpServers": {
    "rivet-diagnostics": {
      "command": "/path/to/rivet/target/debug/rivet-diagnostics",
      "args": ["--mcp"]
    }
  }
}
```

Start the console with `make dev/diagnostics` under the same user account.
If you change `RIVET_PROXY_PORT`, set it to the same value for the agent and console.
Each tool call connects to the console through a local socket or Windows named pipe.
On Linux and macOS, both processes must see the same private directory at `/tmp/rivet-diagnostics-<uid>`.
Only the user who runs Diagnostics can access this directory.
Agents can discover the tools before the console starts and reconnect after a restart.

Try asking the agent to find the slowest HTTP method and check for CPU or traffic spikes during its slowest calls.

| Read-only tool | Example input | What the agent receives |
| --- | --- | --- |
| `overview` | `{}` | Session time, retention bounds, totals, open connections and the latest sample |
| `methods` | `{"limit":5}` | HTTP methods ranked by p95, with median, maximum, calls, failures and bytes |
| `events` | `{"source":"Http","min_us":50000}` | HTTP exchanges that took at least 50 ms |
| `samples` | `{"from_ms":12000,"to_ms":16000}` | Traffic rates and process measurements from 12 through 16 seconds |

Start with `overview`. Use its `now_ms` as the end of a shared time range for the other tools.
Their optional `from_ms` and `to_ms` include both endpoints. Durations use microseconds.
Each query returns up to 20 rows by default. Set `limit` from 1 through 50.
Narrow the range when `truncated` is true. Events and samples show the newest rows first.

Use `problems_only` to find failures and warnings. Use `name` for an exact label or `connection` for a gateway exchange number.
The process array lists client, server and proxy in order. Missing processes appear as `null`.
Agents read the live history even while the window shows a frozen snapshot.
They cannot control the session, export files or read request bodies through these tools.

## Read the measurements

- Times start when the proxy starts. Each row shows when the proxy observed the event or finished the exchange.
- **Client** reports API time from sending a request through reading the response body. Gateway round trips measure Rivet ping to pong.
- **Server** reports request processing time through response headers, in whole milliseconds. Log arrival order can differ across processes.
- **HTTP** measures time through the last body chunk that Hyper consumes. This includes streaming and backpressure.
- **Methods** uses the matching HTTP rows in memory. Median and p95 use the nearest rank, including failed requests.
- Traffic counts HTTP body and WebSocket payload bytes in each direction. It excludes headers, framing and transport overhead.
- The app samples processes about once a second. CPU can exceed 100% when a process uses multiple logical cores.
- Memory shows resident bytes. Disk counters cover the process lifetime. The inspector shows the last sample at or before the selected event.

The development builds and proxy add overhead. Compare runs with the same build settings and workload.

## What stays in a capture

Diagnostics keeps the latest 4,096 records and 120 samples in memory.
**Export JSON** saves the whole visible snapshot, including rows hidden by filters. Session totals include older traffic.
A frozen snapshot stays available until you resume.

The proxy forwards credentials and bodies to the local server. It retains only numeric measurements and known labels.
It skips unstructured output and log lines larger than 32 KiB. Unknown log messages receive a generic label.
The proxy identifies complete text frames up to 128 KiB. It counts larger frames and fragments without decoding their contents.
Update the allowlists in [labels.rs](../crates/rivet-diagnostics/src/labels.rs) when adding protocol or log names.

## Use existing processes

Run `cargo run --locked -p rivet-diagnostics` to start only the proxy and console.
Point your client at `127.0.0.1:7410`. Direct connections to the server bypass Diagnostics.
The standalone console cannot read another process's log pipes. It leaves existing processes running when you quit.

| Variable | Meaning |
| --- | --- |
| `RIVET_PROXY_PORT` | Port on IPv4 loopback. Defaults to 7410. |
| `RIVET_LISTEN` | Loopback server address. Defaults to `127.0.0.1:7400`. Choose a different port from the proxy. |
| `RIVET_CLIENT_PID` | Optional existing desktop process for standalone sampling. |
| `RIVET_SERVER_PID` | Optional existing server process for standalone sampling. |

The proxy supports local HTTP and WebSockets only. It does not terminate TLS.
