# Operations and configuration

This guide covers running `bitcoin_price_tracker` in containers, tuning runtime
limits, configuring reverse-proxy caching, and troubleshooting common issues.
For API wire formats and `rqlite` schema semantics, see
[docs/source-contract.md](source-contract.md). For internal state machines, see
[docs/state-machines.md](state-machines.md). For measured origin throughput,
see [docs/load-testing.md](load-testing.md).

## Container deployment

The [Dockerfile](../Dockerfile) compiles a static `x86_64-unknown-linux-musl`
release binary and assembles a `FROM scratch` runtime image containing only
`/usr/local/bin/bitcoin_price_tracker`, `/etc/ssl/certs/ca-certificates.crt`,
and minimal `/etc/passwd` + `/etc/group` entries. The final image runs as
UID/GID **10001:10001** with `LANG=C`, `LC_ALL=C`, zero Debian packages, zero
`.so` shared libraries, and no shell, package manager, or writable local volume
requirement. TLS uses Rustls (`aws-lc-rs`) with
`SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt`, and musl supplies built-in
`/etc/hosts` and `/etc/resolv.conf` DNS resolution.

### Local container + `rqlite` quick start

Run a local `rqlite` container and connect `bitcoin_price_tracker` via
`RQLITE_URL`:

```bash
docker build -t btc-matrix .
docker network create btc-net
docker volume create btc-rqlite-data
docker run -d --name btc-rqlite --network btc-net -v btc-rqlite-data:/rqlite/file \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  rqlite/rqlite:10.10.2 -fk
docker run -d --name btc-tracker --network btc-net -p 3000:3000 \
  -e RQLITE_URL=http://btc-rqlite:4001 \
  --read-only --cap-drop ALL --security-opt no-new-privileges btc-matrix
docker exec btc-tracker /usr/local/bin/bitcoin_price_tracker --healthcheck
docker exec btc-tracker /usr/local/bin/bitcoin_price_tracker --readycheck
```

Open `http://localhost:3000`. Stop gracefully with enough grace to cover the
default 25-second HTTP/refresh drain:

```bash
docker stop --time 35 btc-tracker
```

### Podman notes

- Build with `podman build --format docker -t btc-matrix .` to preserve OCI
  `HEALTHCHECK` metadata, then substitute `podman` for `docker` in run commands.

### Multi-replica coordination and schema rules

Stateless `bitcoin_price_tracker` replicas coordinate against a single `rqlite`
Raft cluster (`RQLITE_URL`):

- **Refresh leases (`refresh_leases`):** Before polling upstream exchanges or
  RSS feeds, a replica atomically claims an expiring Raft lease keyed by
  resource (`prices`, `news`) using its `INSTANCE_ID` (defaults to `HOSTNAME`,
  falling back to `tracker-<pid>`). Replicas that observe an unexpired lease held by
  another pod skip upstream polling and synchronize from `rqlite`. Only a
  confirmed lease owner may fetch prices or RSS. On lease errors, each replica
  retains cached data and applies the usual ten-second price attempt gate or
  five-minute news failure backoff.
- **Cluster viewer presence (`pod_presence`):** Each replica maintains its own
  in-memory viewer map (`std::sync::Mutex`) and periodically publishes its
  aggregated local active-viewer count to `pod_presence` (`<= 1` write every
  2 seconds per pod), reading the sum of live remote pods' viewers without
  replicating individual session heartbeats through Raft. Joins and departures
  change local counts immediately. The timer samples the latest total even when
  background provider refresh is disabled. Peer counts are eventually consistent.
  A slow database can delay updates beyond the two-second tick.
- **Schema initialization:** Startup atomically initializes schema version `1`
  in `schema_meta` via `POST /db/request?transaction` and refuses unsupported
  newer schema versions.

Kubernetes manifests (including the 3-node `rqlite` `StatefulSet`, Cilium
network policies, and tracker `Deployment`) live in the separate
`ggaddy/kube-lan-rke2` repository.

## Health check and graceful shutdown

- **Liveness and readiness probes:** `GET /health` verifies HTTP process and
  accept-loop liveness (`200` `{"status":"ok"}`) without contacting `rqlite`, so
  `rqlite` leader elections or quorum loss never crash-loop a healthy tracker
  container. `GET /ready` verifies `rqlite` `level=weak` leader readability and
  schema version `1` without activating viewers or providers, returning `503`
  `{"status":"unavailable"}` on `rqlite` unavailability, Raft quorum loss, or
  once graceful shutdown has begun.
- **Quorum-loss read fallback:** Cached `/api/price` and `/api/news` requests
  serve directly from memory (`tokio::sync::watch`) even when `rqlite` is down.
  If a cold cache load encounters Raft quorum loss on `level=weak`, the store
  falls back to `level=none` local node reads to serve retained quotes while
  `/ready` remains `503`.
- **Container healthchecks:** `bitcoin_price_tracker --healthcheck` and
  `bitcoin_price_tracker --readycheck` probe `/health` and `/ready`
  synchronously over loopback via `std::net::TcpStream` before initializing
  `tracing`, Tokio, or Rustls, requiring no `curl` or shell dependency.
- **Shutdown:** On `SIGINT`/`SIGTERM`, the server stops accepting new
  connections and drains in-flight HTTP requests and any dispatched background
  price refresh within `SHUTDOWN_SECONDS`. Exceeding the drain deadline logs an
  error and exits non-zero. Configure your orchestrator's termination grace
  period longer than `SHUTDOWN_SECONDS + 5` (35 seconds for defaults).

## Configuration and limits

All runtime settings are parsed in [src/config.rs](../src/config.rs) and
[src/main.rs](../src/main.rs). Invalid numeric, URL, or bind values fail startup
with the offending variable name.

| Environment variable | Default | Accepted values |
| --- | --- | --- |
| `RQLITE_URL` | `http://127.0.0.1:4001` | `http://` or `https://` `rqlite` origin with host and optional port (no credentials, path, query or fragment) |
| `INSTANCE_ID` | `$HOSTNAME` if non-empty, else `tracker-<pid>` | 1–128 byte identifier for `refresh_leases` and `pod_presence` |
| `BIND_ADDRESS` | `0.0.0.0:3000` | IP address and port `1`–`65535` (IPv6 example: `[::1]:3000`) |
| `MAX_VIEWERS` | `1000` | `1`–`100000` against the local count plus the latest peer count |
| `REQUESTS_PER_SECOND` | `250` | `1`–`10000` per request group |
| `REQUEST_CONCURRENCY` | `64` | `1`–`1024` per request group |
| `MAX_CONNECTIONS` | `512` | `1`–`4096` remote TCP connections (plus `min(MAX_CONNECTIONS, 4)` loopback slots) |
| `SHUTDOWN_SECONDS` | `25` | `1`–`120` |
| `BACKGROUND_REFRESH` | `true` | `true`/`1` or `false`/`0` (startup pre-warm + periodic 10s price / 5m RSS refresh) |
| `RUST_LOG` | `bitcoin_price_tracker=info` locally; `info` in image | `tracing-subscriber` env filter |

### Request budgets and connection bounds

- **Viewer admission:** Open `GET /api/events` SSE streams hold an RAII
  `StreamPresenceGuard` for their socket lifetime (closing immediately on tab
  hide, client disconnect, or graceful server shutdown), sharing `MAX_VIEWERS`
  with TTL-pruned `POST /api/presence` sessions (TTL 15s). At `MAX_VIEWERS`, new
  SSE streams and new sessions receive HTTP `429` with `Retry-After: 15`.
  A second limit reserves one sixteenth of each pod's ordinary sockets (rounded
  up) for short requests. By default 480 of 512 can carry streams. Beyond this,
  new streams receive the same `429` and close the connection. Setting
  `MAX_CONNECTIONS=1` leaves no room for SSE. With two default replicas the
  theoretical stream ceiling is 960 before accounting for routing imbalance,
  ordinary traffic or pod replacement. Check the logged `max_streams`, observe
  rejection rates and test with one pod unavailable before changing limits.
- **Route groups ([src/limits.rs](../src/limits.rs)):** `/api/price`,
  `/api/events` + `/api/presence`, `/api/news`, `/health` + `/ready`, and UI/assets (`/`, `/assets/*`) each
  have independent token buckets (burst up to 1 second's allowance) and
  concurrency semaphores:
  - `/api/price`, `/api/events` + `/api/presence`, assets: `REQUESTS_PER_SECOND`, `REQUEST_CONCURRENCY`
  - `/api/news`: `REQUESTS_PER_SECOND`, concurrency capped at `min(REQUEST_CONCURRENCY, 8)`
  - `/health` and `/ready`: shared `10` req/s and `4` concurrent handlers
  - Rate exhaustion returns `429` with `Retry-After: 1`; concurrency exhaustion
    returns `503` with `Retry-After: 1`; per-request deadline is `20s` (`408`).
- **HTTP/1 connection limits ([src/lifecycle.rs](../src/lifecycle.rs), [src/handlers.rs](../src/handlers.rs)):**
  HTTP/1.1 with bounded keep-alive (`keep_alive(true)`), 15s header/idle read
  timeout, max 64 headers, 16 KiB read buffer, 25s per-request handler lifetime,
  structured `503` (`Retry-After: 1`, `Connection: close`) shedding when a
  connection pool is saturated, and a 1,024-byte HTTP request body limit
  (`DefaultBodyLimit`). Loopback probes use a separate connection pool so remote
  load cannot starve them.
- **Reverse-proxy responsibility:** No limiter reads forwarded IP headers or
  maintains per-client maps. Enforce TLS and per-client abuse/fairness controls
  at the edge proxy.

## Asset caching and reverse proxies

- Embedded CSS and JS are served at content-hashed URLs
  (`/assets/dashboard.<sha256-16>.css` and `/assets/dashboard.<sha256-16>.js`,
  `bitcoin_price_tracker-f14`) with `Cache-Control: public, max-age=31536000, immutable`
  and matching weak ETags. Unknown or mismatched hashes return `404 Not Found`
  with `Cache-Control: no-store` so a stale hash can never serve mismatched bytes.
- Legacy unhashed routes (`/assets/dashboard.css`, `/assets/dashboard.js`, with
  or without query parameters) remain available for compatibility with
  `Cache-Control: no-cache` and weak ETag `304` revalidation.
- `GET /` references the current build's content-hashed asset URLs and sends
  `Link: rel=preload` headers (for Cloudflare `103 Early Hints`) while keeping
  strict CSP (`script-src 'self'; style-src 'self'`).
- `GET /` (server-rendered initial price and headlines), `/api/*`, `/health`,
  and `/ready` return `Cache-Control: no-store` and omit public CDN cache
  headers so authenticated Cloudflare Access responses are never cached publicly
  at the edge.

## Logging and clock synchronization

- `info` logs report startup/shutdown and provider fetch outcomes/durations;
  `debug` logs add refresh, coverage, and overload decisions. Raw viewer session
  IDs are never logged.
- Observation and lease timestamps use the host clock; keep node time
  synchronization working across `rqlite` and tracker nodes. The container
  itself needs no NTP egress or clock-setting capability.

## Troubleshooting

- **Unready container (`/ready` returns `503`):** Inspect container logs, run
  `/usr/local/bin/bitcoin_price_tracker --healthcheck` and
  `/usr/local/bin/bitcoin_price_tracker --readycheck`, and verify `RQLITE_URL`
  reachability and `rqlite` Raft leader election (`/readyz`).
- **HTTP `429` or busy `503`:** Check viewer/request budgets and proxy traffic.
  These limits do not bypass upstream provider cooldowns; normal dashboard
  retries handle them.
- **No price updates (`STALE` or `UNAVAILABLE`):** Check `provider_health` in
  `GET /api/price`, `rqlite` write health, and outbound HTTPS connectivity;
  `STALE` prices and `rqlite` outages can coexist with a `200` `/health`
  response.
- **Unsupported schema version:** Startup refuses newer `rqlite` `schema_meta`
  versions instead of rewriting them; run a matching application version or
  restore an `rqlite` backup.
