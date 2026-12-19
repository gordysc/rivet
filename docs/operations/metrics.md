# Metrics and tracing

The Rivet server exposes Prometheus metrics on a separate HTTP listener and emits structured tracing spans for every request and background task.

## Enable the metrics listener

The metrics listener is off by default. The public listener on `RIVET_LISTEN` never serves `/metrics`.

> **Caution:** Bind `RIVET_METRICS_LISTEN` to loopback or a private network interface. Never expose the metrics port to the public internet.

1. Set `RIVET_METRICS_LISTEN` to a local or private address, such as `127.0.0.1:9100`.
2. Restart the Rivet server.
3. Request `/metrics` from the metrics address to confirm the text output.

```sh
curl -fsS http://127.0.0.1:9100/metrics
```

The endpoint responds with `Content-Type: text/plain; version=0.0.4; charset=utf-8`.

## Prometheus metrics reference

Every label comes from a bounded set of values. Registered RPC method names come from the server route table, never from raw request paths. Incoming webhook calls (`POST /hooks/{id}/{secret}`) use the fixed method label `webhooks.receive`. Unknown paths add no metric labels.

Tokens, passwords, webhook secrets, webhook IDs, message text, email addresses, workspace IDs, member IDs, and channel IDs never appear in any metric label.

| Metric | Type | Labels | Description |
| --- | --- | --- | --- |
| `rivet_api_requests_total` | Counter | `method`, `outcome` | Total API and webhook calls for each registered method name and outcome. |
| `rivet_api_request_duration_seconds` | Histogram | `method`, `outcome`, `le` | Duration of API and webhook calls in seconds across 11 buckets from `0.005` to `10.0`. |
| `rivet_gateway_connections_open` | Gauge | None | Number of open WebSocket connections on `/gateway` (human and bot). |
| `rivet_gateway_events_published_total` | Counter | None | Total durable workspace events that this server commits to Postgres. |
| `rivet_gateway_events_delivered_total` | Counter | None | Total durable event frames that this server sends to gateway clients. |
| `rivet_gateway_slow_clients_dropped_total` | Counter | None | Total gateway clients closed after a write timeout or excessive feed lag. |
| `rivet_db_pool_connections` | Gauge | `state` | Current Postgres pool connections in the `in_use` or `idle` state. |
| `rivet_db_pool_max_connections` | Gauge | None | Configured limit for the Postgres connection pool. |
| `rivet_db_pool_acquire_duration_seconds` | Histogram | `le` | Wait time in seconds to acquire a connection from the Postgres pool. |
| `rivet_worker_runs_total` | Counter | `worker` | Total runs for each background worker. |
| `rivet_worker_failures_total` | Counter | `worker` | Total failed runs for each background worker. |
| `rivet_worker_oldest_due_age_seconds` | Gauge | `worker` | Age in seconds of the oldest due item for workers with a due queue. |

### Bounded label values

- **`method`**: Any registered RPC method name (such as `messages.post`), plus `webhooks.receive` for incoming webhooks.
- **`outcome`**: `ok`, `invalid`, `unauthenticated`, `forbidden`, `not_found`, `conflict`, `rate_limited`, or `internal`.
- **`state`**: `in_use` or `idle`.
- **`worker`**: `files_sweep`, `thumbnails`, `status_expiry`, `reminders_due`, `saved_due`, `scheduled_messages`, `link_previews`, `link_preview_sweep`, `presence_refresh`, `presence_sweep`, `scheduled_statuses`, `message_retention`, `released_holds`, `event_log_trim`, `sso_sweep`, `app_events`, `workspace_exports`, or `exports_sweep`.

Twelve workers publish `rivet_worker_oldest_due_age_seconds`: `files_sweep`, `status_expiry`, `reminders_due`, `saved_due`, `scheduled_messages`, `link_previews`, `presence_sweep`, `scheduled_statuses`, `event_log_trim`, `app_events`, `workspace_exports`, and `exports_sweep`. Each uses an indexed query during its pass so scrapes add no database load.

`files_sweep` covers unshared uploads (outside forwards and scheduled messages) and queued storage deletions for files, thumbnails, and custom emoji. `thumbnails` tracks background image thumbnail generation, which updates both owning and forwarded messages.

## Example Prometheus scrape configuration

```yaml
scrape_configs:
  - job_name: rivet
    scrape_interval: 15s
    metrics_path: /metrics
    static_configs:
      - targets:
          - 127.0.0.1:9100
```

## Request IDs and tracing spans

Every HTTP response includes an `x-request-id` header. If a client or reverse proxy sends a safe `x-request-id` value (1 to 128 ASCII letters, digits, `.`, `_`, or `-`), the server reuses it. Otherwise the server generates a UUIDv7 value.

The server records structured `tracing` spans for HTTP requests (`http.request`), RPC calls (`api.call`), and background worker passes (`worker.run`). Set `RIVET_LOG_JSON=true` to emit one JSON log object per line for log collectors.

The default build omits OpenTelemetry export so that the server binary stays small and avoids extra gRPC dependencies.
