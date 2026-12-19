# Health checks

The Rivet server provides separate endpoints for liveness and readiness probes on the main listener (`RIVET_LISTEN`).

## Endpoints

| Path | Purpose | Touches Postgres | Status when healthy | Status during drain |
| --- | --- | --- | --- | --- |
| `GET /livez` | Liveness probe | No | `200 ok` | `200 ok` |
| `GET /readyz` | Readiness probe | Yes | `200 ok` | `503 draining` |
| `GET /health` | Compatibility alias for `/readyz` | Yes | `200 ok` | `503 draining` |

### Liveness (`GET /livez`)

`/livez` confirms that the HTTP runtime accepts and answers requests. It never queries Postgres and never fails because of a graceful shutdown.

Point process restarts (such as a Kubernetes `livenessProbe`) at `/livez`. If a liveness probe fails when Postgres restarts, the orchestrator restarts healthy chat servers needlessly.

### Readiness (`GET /readyz` and `GET /health`)

`/readyz` checks whether the server can serve live traffic right now.

1. If shutdown has started, `/readyz` returns `503 Service Unavailable` with body `draining` at once.
2. Otherwise `/readyz` acquires a Postgres connection and runs `SELECT 1` within `RIVET_READINESS_TIMEOUT_SECS` (default `2` seconds).
3. If the query succeeds before the timeout, `/readyz` returns `200 OK` with body `ok`.
4. If the query fails or times out, `/readyz` returns `503 Service Unavailable` with body `not ready`.

`/health` runs the same handler as `/readyz` so existing Docker Compose and load balancer checks continue to work.

## Configuration

| Environment variable | CLI flag | Default | Description |
| --- | --- | --- | --- |
| `RIVET_READINESS_TIMEOUT_SECS` | `--readiness-timeout-secs` | `2` | Maximum time in seconds for the Postgres check in `/readyz` and `/health`. |

Make sure your probe timeout in Docker, Kubernetes, or your load balancer is larger than `RIVET_READINESS_TIMEOUT_SECS`. A probe timeout of `5` seconds works well with the default `2` second database timeout.

## Check the probes manually

1. Send a request to `/livez`.

```sh
curl -i http://127.0.0.1:7400/livez
```

2. Send a request to `/readyz`.

```sh
curl -i http://127.0.0.1:7400/readyz
```

Both responses return `200 OK`, the body `ok`, and an `x-request-id` header.
