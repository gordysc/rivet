# Graceful shutdown and drain

Rivet finishes active requests and spreads client reconnects when it stops. When the process receives `SIGTERM` or `SIGINT` (Ctrl+C), it drains traffic in fixed stages.

## Shutdown sequence

1. **Fail readiness.** `/readyz` and `/health` return `503 Service Unavailable` immediately. `/livez` stays `200 OK`.
2. **Wait for the load balancer.** The server waits `RIVET_DRAIN_WAIT_SECS` while proxies remove this instance from rotation.
3. **Stop new connections.** The public listener closes and accepts no new TCP connections.
4. **Reconnect open gateways with jitter.** Each open `/gateway` WebSocket waits a random delay inside `RIVET_GATEWAY_DRAIN_JITTER_SECS` and closes with RFC 6455 code `1001` (`Going Away`). Clients reconnect to another server with backoff and resume from their last event sequence.
5. **Finish active work.** In-flight HTTP calls run to completion. Background workers finish their current unit of work and exit before the next pass.
6. **Enforce a hard deadline.** If any request, gateway, or worker does not finish within `RIVET_DRAIN_TIMEOUT_SECS`, the server logs the remaining counts and exits.

The separate metrics listener (`RIVET_METRICS_LISTEN`) stays up until the drain finishes so Prometheus can scrape the final counts.

## Environment variables

| Environment variable | CLI flag | Default | Description |
| --- | --- | --- | --- |
| `RIVET_DRAIN_WAIT_SECS` | `--drain-wait-secs` | `5` | Seconds to wait after `/readyz` fails before the listener stops. |
| `RIVET_GATEWAY_DRAIN_JITTER_SECS` | `--gateway-drain-jitter-secs` | `5` | Window in seconds for jittered WebSocket `1001` close frames. |
| `RIVET_DRAIN_TIMEOUT_SECS` | `--drain-timeout-secs` | `30` | Hard deadline in seconds after the listener stops. |

> **Caution:** Set the orchestrator grace period higher than `RIVET_DRAIN_WAIT_SECS` plus `RIVET_DRAIN_TIMEOUT_SECS`. If the orchestrator sends `SIGKILL` too early, active calls abort.

For the defaults (`5` + `30` = `35` seconds), configure a grace period of at least `45` seconds.

## Docker Compose example

Add `stop_grace_period`, a readiness health check, and drain settings to the `server` service in `compose.yaml`:

```yaml
services:
  server:
    image: ghcr.io/gordysc/rivet-server:latest
    stop_signal: SIGTERM
    stop_grace_period: 45s
    environment:
      DATABASE_URL: postgres://rivet:${POSTGRES_PASSWORD}@postgres:5432/rivet
      REDIS_URL: redis://:${REDIS_PASSWORD}@redis:6379
      RIVET_LISTEN: 0.0.0.0:7400
      RIVET_METRICS_LISTEN: 127.0.0.1:9100
      RIVET_READINESS_TIMEOUT_SECS: "2"
      RIVET_DRAIN_WAIT_SECS: "5"
      RIVET_GATEWAY_DRAIN_JITTER_SECS: "5"
      RIVET_DRAIN_TIMEOUT_SECS: "30"
    healthcheck:
      test: ["CMD-SHELL", "wget -q -O /dev/null http://127.0.0.1:7400/readyz"]
      interval: 5s
      timeout: 5s
      retries: 3
```

## Kubernetes example

Use `/livez` for the liveness probe, `/readyz` for the readiness probe, and match `terminationGracePeriodSeconds` to the drain settings:

```yaml
apiVersion: apps/v1
kind: Deployment
metadata:
  name: rivet-server
spec:
  replicas: 3
  strategy:
    type: RollingUpdate
    rollingUpdate:
      maxUnavailable: 0
      maxSurge: 1
  template:
    metadata:
      labels:
        app: rivet-server
    spec:
      terminationGracePeriodSeconds: 50
      containers:
        - name: rivet-server
          image: ghcr.io/gordysc/rivet-server:latest
          ports:
            - name: http
              containerPort: 7400
            - name: metrics
              containerPort: 9100
          env:
            - name: RIVET_LISTEN
              value: "0.0.0.0:7400"
            - name: RIVET_METRICS_LISTEN
              value: "0.0.0.0:9100"
            - name: RIVET_READINESS_TIMEOUT_SECS
              value: "2"
            - name: RIVET_DRAIN_WAIT_SECS
              value: "10"
            - name: RIVET_GATEWAY_DRAIN_JITTER_SECS
              value: "10"
            - name: RIVET_DRAIN_TIMEOUT_SECS
              value: "30"
          livenessProbe:
            httpGet:
              path: /livez
              port: http
            initialDelaySeconds: 5
            periodSeconds: 10
            timeoutSeconds: 3
          readinessProbe:
            httpGet:
              path: /readyz
              port: http
            initialDelaySeconds: 2
            periodSeconds: 5
            timeoutSeconds: 5
            failureThreshold: 2
```

Do not expose the `metrics` port through a public `Ingress` or `LoadBalancer` service. Scrape it inside the cluster with a `ServiceMonitor` or private Prometheus target.
