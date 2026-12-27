# Bitcoin Price Tracker

A Rust/Axum BTC/USD price tracker with an embedded dark-only dashboard, four
upstream price providers, `rqlite` Raft persistence, a server-parsed Bitcoin.com
RSS ticker, and a non-root static musl `FROM scratch` container image. Dashboard
HTML, CSS, and JavaScript are embedded in the binary with zero external CSS
frameworks, frontend build steps, or runtime CDN dependencies.

## Quick start

Start a local `rqlite` instance on `127.0.0.1:4001` (or point `RQLITE_URL` at an
existing `rqlite` node), install Rust with `rustup` (which selects the pinned
`1.100.1` toolchain in [rust-toolchain.toml](rust-toolchain.toml)), and run from
the repository root:

```bash
docker run -d --name btc-rqlite -p 127.0.0.1:4001:4001 rqlite/rqlite:10.10.2
cargo run --locked
```

Open `http://localhost:3000` in a visible browser tab.

- Prices, provider health, RSS headlines, refresh leases, and pod viewer counts
  persist to `rqlite` (`RQLITE_URL`, default `http://127.0.0.1:4001`); only the
  latest merged snapshot and bounded coordination rows (`< 20` rows total) are
  retained — this is not a historical time-series database.
- An empty `rqlite` store is ready (`GET /health` and `GET /ready` return `200`).
  On startup, background pre-warm (`BACKGROUND_REFRESH=true` by default) begins
  fetching quotes and RSS headlines immediately; `GET /api/price` returns HTTP
  `503` with status `UNAVAILABLE` only until the first valid quote commits.

## How it works

- **Indicative average from four providers:** Combines CoinGecko (`aggregate`),
  Coinbase (`spot`), Kraken (`last_trade`), and Gemini (`bid`) quotes. Only
  configured providers with observation ages under 90 seconds contribute to
  `average_price` and `spread`.
- **Server-Sent Events (`GET /api/events`) + `StateActor` `tokio::sync::watch`:**
  Visible tabs open a single persistent `EventSource('/api/events')` stream
  (closed immediately when hidden; reconnected with `1s–5s` jitter on error,
  falling back to `GET /api/price` + `GET /api/news` only if `EventSource` is
  unavailable). An RAII `StreamPresenceGuard` on the open SSE stream tracks
  active viewers without `POST /api/presence` heartbeat timers. At defaults,
  each pod admits up to 480 streams and reserves 32 sockets for short requests.
  Each pod writes its aggregate count on a two-second timer. Price and RSS
  updates stream directly from immutable `Arc<PublishedState>` snapshots over
  `tokio::sync::watch` (`15s` `event: ping` frames, `0` database/upstream lock
  contention on reads); one background refresh runs at a time (coordinated
  locally by `StateActor` and cluster-wide by `rqlite` `refresh_leases`), gated
  to at most once every 10 seconds with per-provider exponential backoff
  (`10s` → `300s`, honoring longer `Retry-After` hints).
- **Server-rendered initial shell and isolated RSS feed:** `GET /` injects the
  latest cached price and headlines directly into HTML under strict CSP with
  content-hashed immutable `/assets/dashboard.<hash>.{css,js}` bundles and
  `Link: rel=preload` hints. `GET /api/news` parses Bitcoin.com RSS server-side
  into up to 30 validated JSON headline items cached in memory and persisted to
  `rqlite` for 5 minutes with a single background refresh (12s timeout) and its
  own request concurrency budget so feed stalls never block price reads or
  health probes.
- **Multi-replica Raft coordination:** Multiple stateless tracker replicas can
  share a 3-node `rqlite` cluster using `refresh_leases` and `pod_presence`
  tables so upstream providers are not double-polled and viewer counts aggregate
  across pods. On Raft quorum loss, `/ready` returns `503` while cached and
  `level=none` local `rqlite` reads keep serving retained quotes.

## Quick API check

With `rqlite` and the server running locally:

```bash
curl http://localhost:3000/health
curl http://localhost:3000/ready
curl -N --max-time 2 http://localhost:3000/api/events
curl http://localhost:3000/api/price
curl http://localhost:3000/api/news
```

`GET /api/events` admits a live SSE viewer (released automatically when the
stream closes) and immediately emits `event: price` and `event: news` frames
followed by live updates, separate `event: viewers` count changes and `15s`
`event: ping` heartbeats. `GET /api/price`,
`GET /api/news`, and `POST /api/presence` remain available for SSR, CLI probes,
and non-SSE fallback. See [docs/source-contract.md](docs/source-contract.md) for
the full wire contract.

## Documentation

| Goal | Canonical document |
| --- | --- |
| Run in Docker/Podman, configure env vars/limits, caching, troubleshoot | [docs/operations.md](docs/operations.md) |
| Inspect HTTP endpoints, JSON fields, freshness rules, `rqlite` schema | [docs/source-contract.md](docs/source-contract.md) |
| Inspect internal state machines, invariants, and transition tables | [docs/state-machines.md](docs/state-machines.md) |
| Run Rust, Playwright, container, or Selenium tests; CI & releases | [docs/development.md](docs/development.md) |
| Run local origin load tests or inspect measured capacity limits | [docs/load-testing.md](docs/load-testing.md) |
| Review active security controls, advisory checks, and `.grype.yaml` policy | [SECURITY.md](SECURITY.md) |
| Coding-agent conventions and workflow | [AGENTS.md](AGENTS.md) |

### Work tracking and historical archives

Active tasks, blockers, and project memory live in **Beads** (`bd ready`,
`bd show <id>`, `bd prime`); `.beads/issues.jsonl` is a passive export, not the
issue database.

Dated records are archived separately so they are not confused with current
policy or active work queues:

- [docs/security/review-history.md](docs/security/review-history.md) and
  [docs/security/](docs/security) — dated dependency/image advisory reviews,
  machine-readable scan evidence, and October 2026 edge observations
- [docs/archive/audit-history.md](docs/archive/audit-history.md) — archived
  September–October 2026 implementation and audit history
- [docs/archive/security-audit-2026-09.md](docs/archive/security-audit-2026-09.md)
  — archived September 2026 security audit and v2.7.0 remediation report
- [docs/archive/project-plan.md](docs/archive/project-plan.md) — original
  project brief
