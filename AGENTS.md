# Agent instructions

## Work tracking

Use **Beads (`bd`) for all task tracking**, dependencies, blockers, and persistent
project memory. Read the [project Beads skill](.agents/skills/beads/SKILL.md) and
run `bd prime` for full workflow context; run it again after context recovery.
Do not create markdown task trackers or MEMORY.md files. Use `bd remember` for
persistent knowledge.

```bash
bd ready                 # Find available work
bd show ISSUE_ID         # Replace ISSUE_ID with the selected issue
bd update ISSUE_ID --claim # Claim atomically before implementation
bd create --title="..." --description="..." --type=task --priority=2
bd close ISSUE_ID        # Close only after the work is actually complete
```

Issues live in a local Dolt database managed by `bd`. `.beads/issues.jsonl` is a
passive export, not the source of truth; do not import it during normal work.
Cross-machine sync uses `bd dolt push/pull` and `refs/dolt/data` on the git remote,
separate from code branches under `refs/heads/*`. Use `bd where` to locate the
active workspace. See the [Beads sync concepts](https://github.com/gastownhall/beads/blob/main/docs/core-concepts/sync-concepts.md).

The active profile is **team-maintainer**: after completing authorized work and
passing appropriate checks, automatically commit the task's changes, push the
code branch to its configured Git remote, and sync Beads with `bd dolt pull` and
`bd dolt push`. No separate confirmation is needed for these routine steps.
Review incoming changes before integrating them, preserve unrelated work, and
use an isolated worktree when a dirty or divergent checkout needs integration.
Do not force-push, discard work, or rewrite shared history. Report exact commands
and errors for blocked steps. Current user and orchestrator instructions override
this policy; tool approval settings remain independent of repository authority.

## Build and validation

Run from the repository root. Rust 1.100.1, rustfmt, and Clippy are pinned by
[rust-toolchain.toml](rust-toolchain.toml); use locked dependencies:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Dashboard changes also need deterministic Chromium tests (Node.js 20 or newer):

```bash
npm ci --prefix tests/browser
npm exec --prefix tests/browser -- playwright install chromium
npm test --prefix tests/browser
```

See [docs/development.md](docs/development.md) for Linux browser dependencies,
embedded-asset checks, load-harness tests, optional Kache, Selenium, and
container verification.
Runtime-image/native-dependency changes require the documented final-image
verification and advisory review; the verifier needs host Python 3 and `readelf`.

## Architecture

The application is a Rust/Axum process backed by an `rqlite` Raft cluster
(`RQLITE_URL`) with embedded HTML/CSS/JavaScript and a static musl
`FROM scratch` container image. There is no frontend build step. Each replica
runs a single-writer `StateActor` publishing immutable snapshots over
`tokio::sync::watch` for lock-free cached reads while coordinating upstream
refresh ownership (`refresh_leases`) and cluster-wide viewer presence
(`pod_presence`) across pods via `rqlite`. Rate limits and per-provider backoff
remain per-pod. Kubernetes manifests and rollout evidence live in the separate
`ggaddy/kube-lan-rke2` repository.

| Area | Source |
| --- | --- |
| Startup, configuration, `StateActor` + `watch` snapshots | `src/main.rs`, `src/config.rs`, `src/state.rs` |
| Routes, SSE `/api/events`, and RAII viewer admission | `src/handlers.rs`, `src/presence.rs` |
| Provider adapters, cached prices and refresh coordination/backoff | `src/pricing.rs`, `src/refresh.rs` |
| `rqlite` Raft transactions/leases, models, freshness/aggregates | `src/rqlite.rs`, `src/models.rs`, `src/freshness.rs` |
| Connection/request limits and shutdown | `src/lifecycle.rs`, `src/limits.rs` |
| Embedded dashboard and security/cache headers | `src/ui.rs`, `src/ui.html`, `src/dashboard.js`, `src/dashboard.css` |
| Server-parsed RSS cache persisted to `rqlite` | `src/news.rs` |
| Local provider/`MockRqlite`/clock fixtures and regressions | `src/test_support.rs`, `src/api_tests.rs`, `src/operations_tests.rs`, `tests/browser/dashboard.test.mjs` |

## Conventions

- Preserve [the price/source contract](docs/source-contract.md). Quote observation
  times, snapshot persistence time, and provider health have different meanings.
- Serve cached prices and news from the `tokio::sync::watch` state without
  waiting for `rqlite` or upstream provider I/O. Preserve single refresh
  ownership (local `StateActor` + Raft `refresh_leases`), ten-second gates,
  per-provider backoff, and presence admission.
- Commit quote/health changes atomically in single-request `rqlite`
  `/db/request?transaction` batches with monotonic `last_success_at_unix`
  upserts; do not infer unknown quote ages. Fall back from `level=weak` to
  `level=none` stale reads only on Raft quorum loss while failing `/ready`.
- Use local provider fixtures, `MockRqlite`, and injected clocks for tests;
  ordinary tests must not depend on external `rqlite` processes or public
  provider availability.
- Render variable browser content as text, preserve bounded requests/visibility
  ownership, and maintain the CSP. Keep raw viewer IDs out of logs and internal
  `rqlite` URLs or transport diagnostics out of public responses.
- Follow [SECURITY.md](SECURITY.md) for static `FROM scratch` binary invariants
  and advisory exceptions. Do not suppress findings or extend review deadlines
  to pass CI.
- Keep current work in Beads. [docs/archive/audit-history.md](docs/archive/audit-history.md),
  [docs/archive/security-audit-2026-09.md](docs/archive/security-audit-2026-09.md),
  [docs/archive/project-plan.md](docs/archive/project-plan.md), and
  [docs/security/review-history.md](docs/security/review-history.md) preserve dated
  history, not current work queues.
- AGENTS.md and CLAUDE.md are independent files. Keep their substantive guidance
  identical when editing either one.

## Non-interactive commands

Use non-interactive flags so aliases or prompts cannot hang an agent. For
operations already authorized by the task, use `cp -f`, `mv -f`, and `rm -f`;
for recursive operations use `cp -rf` and `rm -rf`. These flags do not authorize
destructive changes. Use `ssh -o BatchMode=yes`, `scp -o BatchMode=yes`,
`apt-get -y`, and `HOMEBREW_NO_AUTO_UPDATE=1` with `brew` when applicable.

## Session completion

Before reporting completion:

1. Record remaining work/blockers in Beads and close only completed issues.
2. Run checks appropriate to the changes and report their results/limits.
3. Run `git status` and review the diff for unintended changes.
4. Follow the team-maintainer profile: integrate incoming changes safely, commit
   task changes, push the code branch, and pull/push Beads Dolt data. Verify the
   resulting Git and Beads status; report commits, remote branches, and any
   incomplete or blocked step.

Do not stop completed, authorized local work merely because a later release or
deployment step would need authorization. Automatic code pushes do not authorize
release tags, image publication, or production deployments. If a required
sync/push fails, report the exact command and error rather than claiming success.
