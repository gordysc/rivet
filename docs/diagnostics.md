# Rivet Diagnostics

Use this Rune app to trace a local development session. It runs a reverse proxy between the desktop app and the server.

![A desktop operation with overlapping request, server and rendering stages](assets/diagnostics-dark.png)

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
The client also flags answers it cannot download or decode. These records keep the HTTP status and elapsed time.
Select **Follow this socket** on a gateway frame to include its handshake and other frames.
Search for a method, frame name, direction, severity or status. Use `#12` for exchange 12 or `@5000` for events within two seconds of startup time 5 s.

![HTTP methods ranked by their 95th percentile duration](assets/diagnostics-light.png)

## Trace one operation

Select an HTTP exchange with a trace number. Select **Trace operation** to freeze a waterfall of its observed stages.
Select a bar for the stage duration and preceding process sample.
The launcher assigns an operation number at desktop dispatch. The temporary client sends it to the local proxy in `x-request-id`.
A process-local workspace alias separates event positions across workspaces.
The waterfall matches committed event positions with gateway frames and store updates.
A frame link identifies the next drawn frame after a callback or store update.

Intervals can overlap. Log arrival times have millisecond precision and can differ across pipes.
A frame link does not prove that a specific pixel changed.
Calls without a desktop callback, missing log records and events outside the capture can leave gaps.
The workspace lock measurement includes the database round trip.
**Slowest** ranks individual exchanges. **In flight** shows the age, header state and byte counts of outstanding requests.

## Inspect the desktop and server

**Actions** orders desktop API operations by time from dispatch through the completion callback.
**Rendering** orders Rune frames by duration. Select a frame for input, view, layout, paint and encoding times.
The inspector also shows layout nodes and cumulative rebuilds.
A frame exceeds its budget when its work takes longer than one refresh interval.
The console assumes 60 Hz when Rune has no refresh rate.
Skipped frames include occluded windows. A missing presentation timestamp can also mean the system discarded the timestamp.
Where Rune supplies both timestamps, a presentation over half a refresh after its target counts as late.

**Health** shows Postgres connections, acquisition time, slow query warnings, lock queries, worker failures and overdue work.
It also shows gateway rates, ping times, retries, replay counts, reloads and recovery time.
Server counters come from the same registry as [Prometheus metrics](operations/metrics.md). No extra listener opens.
Compare resident memory with retained timelines, threads, confirmed messages, lists and canvases before and after repeating an action.
A growing cache alone does not establish a leak.

**Incidents** lists triggers. **Open latest incident** retrieves the latest automatic copy even after live history rolls over.
Triggers include an abnormal child exit, a failed tunnel and a window that fails to acknowledge a probe within 250 ms.
The client checks the window once per second. One pending check prevents a backlog while the window is stuck.
A 500 ms HTTP call, 100 ms frame or 64 MiB resident memory increase between consecutive samples also triggers a copy.

## Simulate network conditions

Select **Network**. Rules affect live traffic even while you inspect a frozen capture.
Select **Normal** to restore forwarding for new calls. Existing HTTP transfers keep their starting rule.

| Preset | Effect |
| --- | --- |
| Slow | Adds 250 ms per request and limits each stream to 128 KiB/s |
| Unstable | Adds up to 400 ms of jitter and rejects every fourth request with HTTP 503 |
| Offline | Closes gateways and rejects new calls with HTTP 503 |
| Gateway only | Closes gateways and blocks upgrades while HTTP continues |

Enter `method=messages.post ms=300 every=2 status=429` to delay posts and reject every second post.
Select **Apply rule**. Omit `method` to match all requests.
Use `ms` for up to 120 seconds of delay and `jitter` for up to 60 seconds of extra delay, both in milliseconds.
Use `kib` for KiB/s per stream. Zero removes the limit.
A delay longer than the client timeout lets you check timeout handling.
Use `status` from 400 through 599 and an optional `every` interval from 1 through 10,000.
The proxy rejects matching calls before forwarding them. It never retries a write.

## Select and compare captures

Drag across a chart to freeze an interval. Select the interval button to restore the full range.
Combine search terms with spaces. For example, `messages ms>=50 400..499` finds slow client errors.
Use `4xx` for any HTTP status from 400 through 499.
Enter a local name and select **Mark live** to add a bookmark. The console keeps up to 256 names locally.
Exports and agents see the marker and time only.
**Clear history** removes live rows, samples and the latest incident. Session totals, running transfers and pinned copies remain.

1. Select **Open JSON** or choose an interval in the live recording.
2. Select **Set baseline**.
3. Open a second file or resume the recording.
4. Select **Compare** to inspect p95, calls, failures, frame budgets and memory.

The console accepts JSON files up to 8 MiB. It replaces unrecognized labels before displaying or sharing them.
**Export range** includes only rows and samples inside the selected interval. Totals remain session-wide.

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
| `methods` | `{"limit":5}` | HTTP methods ranked by p95, with p99, median, maximum, calls, rates, failures and bytes |
| `events` | `{"source":"Http","min_us":50000}` | HTTP exchanges that took at least 50 ms |
| `samples` | `{"from_ms":12000,"to_ms":16000}` | Traffic rates and process measurements from 12 through 16 seconds |
| `trace` | `{"id":47}` | Stages linked to operation 47 |
| `slowest` | `{"limit":5}` | Individual HTTP exchanges ordered by duration |
| `in_flight` | `{}` | Outstanding HTTP exchanges with age in microseconds |
| `frames` | `{"from_ms":5000}` | Frame measurements, presentation warnings and window stalls |
| `health` | `{}` | Database, worker, gateway, rendering and memory summary |
| `compare` | `{"id":101,"snapshot_id":102}` | Baseline 101 and later snapshot 102, grouped by method |
| `incidents` | `{}` | Retained automatic snapshot triggers |

Start with `overview`. Pass its `snapshot_id` to keep a fixed data set across calls.
Use `incident_id` as the snapshot number for the latest automatic copy.
Opening a file or setting a baseline also shows an MCP snapshot number in the inspector.
The console retains eight numbered snapshots. An expired number returns an error.
Omit `snapshot_id` for live data.
The optional `from_ms` and `to_ms` include both endpoints. Durations use microseconds.
Each query returns up to 20 rows by default. Set `limit` from 1 through 50.
Pass `next_cursor` as `cursor` with the same filters and snapshot when `truncated` is true. Events and samples show the newest rows first.

Use `problems_only` to find failures and warnings. Use `name` for an exact label or `connection` for a gateway exchange number.
The process array lists client, server and proxy in order. Missing processes appear as `null`.
Use `status_min` and `status_max` to filter events by HTTP status. Live queries continue while the window is frozen.
They cannot control the session, export files or read request bodies through these tools.

## Read the measurements

- Times start when the proxy starts. Each row shows when the proxy observed the event or finished the exchange.
- **Client** reports API time from sending a request through reading the response body. Gateway round trips measure Rivet ping to pong.
- **Server** reports request processing time through response headers, in whole milliseconds. Log arrival order can differ across processes.
- **HTTP** measures time through the last body chunk that Hyper consumes. This includes streaming and backpressure.
- **Methods** uses the matching HTTP rows in memory. Median, p95 and p99 use the nearest rank, including failed requests. Rates span the matching exchanges, with a one-second minimum.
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
The build generates method and gateway labels from core declarations.
Add new fixed log labels to [labels.rs](../crates/rivet-diagnostics/src/labels.rs).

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
