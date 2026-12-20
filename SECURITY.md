# Security policy

This document describes the repository's active security controls, automated
advisory checks, and runtime exception policy. Dated review logs and edge
observations live in [docs/security/review-history.md](docs/security/review-history.md);
the archived September 2026 audit is in
[docs/archive/security-audit-2026-09.md](docs/archive/security-audit-2026-09.md).
Setup and runtime operations are in [docs/operations.md](docs/operations.md);
current work is tracked in Beads.

## Dependency advisories

[CI](.github/workflows/ci.yml) runs `cargo audit --deny warnings` and
`npm audit --audit-level=low` on pull requests, pushes to `master`, and weekly.
Both jobs fail visibly without `continue-on-error`. RustSec uses `cargo-audit`
`0.23.0` with the application's pinned Rust `1.100.1` toolchain. Browser test
packages in `tests/browser` are included in the npm scan.

There are currently no accepted Rust or npm advisories. Before adding an
advisory ID to `.cargo/audit.toml`, record its affected dependency/path, why
upgrading or removing it is not possible, actual exposure, mitigations, owner,
expiry date, and removal issue here and in
[review history](docs/security/review-history.md). Remove the exception once a
fix is available. Never suppress a scanner failure merely to pass CI.

## Runtime images and release checks

The [Dockerfile](Dockerfile) builds a static `x86_64-unknown-linux-musl`
executable on a digest-pinned Rust `1.100.1` image and assembles a `FROM scratch`
runtime image containing only `/usr/local/bin/bitcoin_price_tracker`,
`/etc/ssl/certs/ca-certificates.crt`, and minimal non-root `/etc/passwd` and
`/etc/group` entries. The final image runs as UID/GID `10001:10001` with
`LANG=C`, `LC_ALL=C`, zero OS `.deb` packages, zero dynamic `.so` shared
libraries, and no shell or package manager. [Dependabot](.github/dependabot.yml)
checks Docker digests, GitHub Actions, Cargo, and browser npm dependencies
weekly. Deployments must still enforce a read-only root filesystem, drop
capabilities, disable privilege escalation and service-account token mounts, and
restrict network access; an image alone does not provide workload isolation.

Release tags (`vMAJOR.MINOR.PATCH`) trigger
[.github/workflows/container.yml](.github/workflows/container.yml), which reruns
exact-commit CI, verifies the tagged commit matches current `master`, builds a
local candidate, runs [scripts/verify_runtime.py](scripts/verify_runtime.py)
and [scripts/verify_runtime_network.py](scripts/verify_runtime_network.py),
scans that exact candidate with Grype `v0.124.0`, checks exception expiry via
[scripts/check_image_exceptions.py](scripts/check_image_exceptions.py), and
publishes that same candidate without rebuilding. PR/master CI scans its built
image; weekly CI also resolves and scans the published `latest` digest.
Unreviewed High/Critical findings fail these jobs, including unfixed findings;
lower severities remain visible in logs.

Checked-in [GitHub ruleset snapshots](.github/rulesets) require a pull request,
resolved review threads, and all five CI checks (`rust`, `browser`,
`advisories`, `npm-advisories`, `runtime`) against an up-to-date `master`
branch without admin bypass (zero external approvals for a sole maintainer).
Separate rulesets restrict `v*` tag creation to admins and forbid tag moves or
deletion. Verify live repository settings directly in GitHub when needed, and
protect the maintainer account and `DOCKERHUB_TOKEN` secret.

## Runtime advisory policy

Authoritative exception matchers and the enforced review deadline live in
[.grype.yaml](.grype.yaml).

- **Current review deadline:** before **2027-01-18** (enforced by
  [scripts/check_image_exceptions.py](scripts/check_image_exceptions.py) in CI
  and release workflows).
- **Owner:** repository maintainer `ggaddy`.
- **Next review tracking:** Beads `bitcoin_price_tracker-wvo`.
- **Latest review evidence:**
  [December 18, 2026 dependency refresh and exception renewal](docs/security/review-history.md#december-18-2026-dependency-refresh-and-exception-renewal)
  and [exception-renewal-2026-12-18.json](docs/security/exception-renewal-2026-12-18.json),
  followed by the Slice 3 migration from bundled `rusqlite`/Debian distroless
  `cc` to `rqlite` and a static musl `FROM scratch` runtime image.

### Active candidate runtime image exceptions

**None (`0`).** The candidate `FROM scratch` image contains zero Debian binary
packages and zero dynamically linked shared libraries.
[scripts/verify_runtime.py](scripts/verify_runtime.py) and
[scripts/verify_runtime_network.py](scripts/verify_runtime_network.py) inspect
the exact candidate image filesystem and ELF headers to enforce:

- Only one ELF binary (`/usr/local/bin/bitcoin_price_tracker`), with no ELF
  `INTERP` program header, zero `(NEEDED)` shared libraries, and zero `.so`
  files loaded in `/proc/self/maps` after DNS and Rustls TLS handshakes.
- Zero `/var/lib/dpkg` or `/var/lib/apt` package metadata, zero setuid/setgid
  entries, no `/bin/sh`, non-root `10001:10001` execution, and `LANG=C` /
  `LC_ALL=C`.

### Transitional published-image matchers

Six exact-version Debian 13 matchers (`CVE-2026-146837` and `CVE-2026-146838`
on `libc6` `2.41-12+deb13u6`; `CVE-2026-95619` and `CVE-2026-102010` on
`gcc-14-base` and `libgcc-s1` `14.2.0-19`) remain in [.grype.yaml](.grype.yaml)
**strictly as transitional coverage for weekly scheduled `published-image` scans
of still-published `v2.11.1` (`agaddy/bitcoin_price_tracker:latest`)** until the
first static `FROM scratch` release tag replaces `latest`
(`bitcoin_price_tracker-wvo`). Earlier `v2.11.0` (`2.41-12+deb13u4`) matchers
were retired after `v2.11.1` replaced `v2.11.0` on `latest`. Once the static
`FROM scratch` release is published to `latest`, retire all six remaining
transitional Debian matchers so `.grype.yaml` holds zero ignore entries.

## Application containment

- **Upstream and `rqlite` clients:** Fixed public provider endpoints in
  [src/config.rs](src/config.rs) use an HTTPS-only Rustls client with redirects
  disabled, 2s connect / 5s total timeout (12s for RSS), 64 KiB cap for price
  responses, and 2 MiB cap for RSS feeds. `rqlite` persistence uses a dedicated
  client against validated `RQLITE_URL` (`http://` or `https://`, redirects
  disabled, 1s connect / 3s total timeout) with fixed parameterized SQL batches
  in [src/rqlite.rs](src/rqlite.rs).
- **Origin admission & HTTP/1 bounds:** Connection admission happens before HTTP
  parsing (`MAX_CONNECTIONS`, default `512` remote slots plus up to `4` separate
  loopback slots for health/readiness probes and `128` bounded `503` overflow
  shedding slots), with HTTP/1.1 keep-alive, 15s header/idle read timeout, 64
  max headers, 16 KiB read buffer, 25s per-request handler lifetime, and a
  1,024-byte request body limit ([src/lifecycle.rs](src/lifecycle.rs),
  [src/handlers.rs](src/handlers.rs)). See
  [docs/operations.md](docs/operations.md#configuration-and-limits).
- **Browser security headers:** Responses send strict CSP (`default-src 'none'`,
  same-origin scripts/styles/fonts/connections, no inline scripts,
  `frame-ancestors 'none'`), `X-Content-Type-Options: nosniff`,
  `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, and
  `Cache-Control: no-store` on `/`, `/api/*`, `/health`, and `/ready`
  ([src/ui.rs](src/ui.rs)); only content-hashed `/assets/dashboard.<hash>.{css,js}`
  are cached publicly.
- **Edge and infrastructure boundary:** No limiter trusts forwarded IP headers
  or tracks per-client keys; enforce TLS and per-client abuse controls at the
  reverse proxy/edge. Treat the tracker as public for abuse controls. Kubernetes
  manifests and rollout evidence live in the separate `ggaddy/kube-lan-rke2`
  repository. Containers use the node clock and require no NTP egress or
  clock-setting capability.
