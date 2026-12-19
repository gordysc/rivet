# Load testing

Use the `rivet-load` binary crate to open many `/gateway` WebSocket connections, post messages at a fixed rate, and measure end-to-end delivery latency.

> **Caution:** Run `rivet-load` only against a dedicated test environment. High connection counts and message rates saturate CPU, memory, and Postgres connections.

By default, `rivet-load` refuses any non-loopback address (`localhost`, `*.localhost`, `127.0.0.0/8`, and `::1`). Pass `--allow-remote` to target another host.

## Prepare the host for 10,000 connections

Each open WebSocket uses one file descriptor on the client and one on the server. Raise operating system limits on both hosts before a large run.

1. Raise the open file limit to at least `65536` in the shell that starts the server and the shell that starts `rivet-load`.

```sh
ulimit -n 65536
```

2. Expand the Linux ephemeral port range on the load generator host if it opens more than 10,000 outbound sockets to one address.

```sh
sudo sysctl -w net.ipv4.ip_local_port_range="10240 65535"
```

3. Size `RIVET_DATABASE_CONNECTIONS` and Postgres `max_connections` for your test hardware.
4. Enable `RIVET_METRICS_LISTEN=127.0.0.1:9100` on the server so you can watch open sockets, pool wait times, and slow-client drops during the run.

## Build and run `rivet-load`

1. Build the load tool in release mode.

```sh
cargo build --release --locked -p rivet-load
```

2. Start with a small local smoke run to confirm connectivity.

```sh
./target/release/rivet-load \
  --server http://127.0.0.1:7400 \
  --connections 100 \
  --rate 10 \
  --duration-secs 15 \
  --format both
```

3. Run the 10,000-connection benchmark and save the JSON output to a file.

```sh
./target/release/rivet-load \
  --server http://127.0.0.1:7400 \
  --connections 10000 \
  --rate 20 \
  --duration-secs 60 \
  --connect-concurrency 512 \
  --format json > load-result.json
```

If you omit `--token`, `--workspace`, and `--channel`, `rivet-load` creates a temporary account, creates a workspace, and posts to `#general`. Pass all three flags to target an existing workspace and channel instead.

## Command-line options

| Option | Default | Description |
| --- | --- | --- |
| `--server` | `http://127.0.0.1:7400` | Target Rivet server URL. |
| `--allow-remote` | `false` | Allow a non-loopback host. |
| `--allow-insecure-http` | `false` | Allow plain `http://` when `--allow-remote` is set. |
| `--connections` | `100` | Number of concurrent `/gateway` WebSocket connections to open. |
| `--rate` | `10.0` | Target `messages.post` calls per second. |
| `--duration-secs` | `30` | Length of the timed measurement window in seconds. |
| `--warmup-secs` | `2` | Wait time in seconds after all connections reach `Ready`. |
| `--drain-secs` | `5` | Extra time in seconds after the post window ends to collect active deliveries. |
| `--connect-concurrency` | `256` | Maximum simultaneous WebSocket handshakes during startup. |
| `--format` | `text` | Output format: `text`, `json`, or `both`. |

## Results

Fill in this table from a real run on your target hardware. No numbers appear here until a real run produces them.

| Date | Hardware | Connections | Post rate (msg/s) | Deliveries/s | p50 (ms) | p95 (ms) | p99 (ms) | p99.9 (ms) | Errors |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| _TBD_ | _TBD_ | _TBD_ | _TBD_ | _TBD_ | _TBD_ | _TBD_ | _TBD_ | _TBD_ | _TBD_ |
