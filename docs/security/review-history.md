# Security review history and dated edge observations

This file preserves dated dependency reviews, runtime image applicability reviews,
and point-in-time edge observations previously stored in `SECURITY.md`.

**Historical evidence only:** package versions, fix availability, scan counts,
older deadlines, and deployment observations below describe conditions on their
named review dates. For the current policy and active exception deadline, see
[SECURITY.md](../../SECURITY.md) and [.grype.yaml](../../.grype.yaml). For
subsequent origin capacity testing, see [docs/load-testing.md](../load-testing.md).

## Recorded dependency and applicability reviews

Each subsection records conditions at its named review date. Package versions,
fix availability, scan counts, older deadlines, and deployment references below
are historical; the current matcher inventory/deadline comes from
[SECURITY.md](../../SECURITY.md) and [.grype.yaml](../../.grype.yaml). Preserve this evidence when a later review supersedes it.

### September 2026 dependency baseline

The P5 dependency update removes the unmaintained `paste` dependency by upgrading
the Selenium client to thirtyfour 0.36.3 with its automatic driver downloader
disabled. The runner supplies a pinned Selenium container. Patched locked
versions include quinn-proto 0.11.15, rustls-webpki 0.103.13, and rand 0.9.3.
See the RustSec database for [quinn-proto](https://rustsec.org/advisories/RUSTSEC-2026-0185.html),
[rustls-webpki](https://rustsec.org/advisories/RUSTSEC-2026-0104.html),
[rand](https://rustsec.org/advisories/RUSTSEC-2026-0097.html), and
[paste](https://rustsec.org/advisories/RUSTSEC-2024-0436.html).

The September update locked Rustls to 0.23.45 (with rustls-webpki 0.103.15), fixing
[RUSTSEC-2026-0285](https://rustsec.org/advisories/RUSTSEC-2026-0285.html).
The audit still fails on every unaccepted advisory.

### November 2026 dependency refresh

The November 1 update locks quinn-proto to 0.11.18, Rustls to 0.23.46,
rustls-webpki to 0.103.16, and both webpki-roots and webpki-root-certs to
1.0.10. These versions address RUSTSEC-2026-0338 through RUSTSEC-2026-0342,
RUSTSEC-2026-0346 through RUSTSEC-2026-0349, and RUSTSEC-2026-0381 through
RUSTSEC-2026-0383. Tokio is locked to the patched 1.51.6 maintenance release
for [RUSTSEC-2026-0386](https://rustsec.org/advisories/RUSTSEC-2026-0386.html),
preserving the application's Rust 1.85.1 toolchain. No Rust advisory exceptions
are added; CI continues to deny all advisory warnings.

### AUD-07 runtime advisory review

Review: 2026-09-08. Owner: repository maintainer `ggaddy`. Tracking: AUD-07 in
[the audit](../archive/security-audit-2026-09.md). Review before **2026-10-08**, enforced in CI by
`scripts/check_image_exceptions.py`. Remove each exception as soon as a supported
base digest fixes/removes the package; re-evaluate it on any dependency/runtime
change. Exceptions match both the CVE and exact Debian binary package version.

The first hardened-image scan found 20 package/advisory matches, down from 225
in the deployed Debian image. PCRE2, its available security update, and the
general-purpose utilities are absent from the new image. Four High/Critical
matches remain in the supported distroless base, with no fixed version offered
by the scanner for Debian 13:

| Finding | Package/version | Exposure review |
| --- | --- | --- |
| [CVE-2026-5450](https://security-tracker.debian.org/tracker/CVE-2026-5450) | `libc6` `2.41-12+deb13u3` | Requires the scanf family with a particular malloc character format/width. The release binary imports no scanf-family function. JSON/numeric parsing uses Rust; no shell/utility exposes this interface. |
| [CVE-2026-5928](https://security-tracker.debian.org/tracker/CVE-2026-5928) | `libc6` `2.41-12+deb13u3` | Requires `ungetwc` and particular overlapping character encodings. The binary imports no wide-stream functions, and request/provider data is handled as UTF-8. |
| [CVE-2026-5435](https://security-tracker.debian.org/tracker/CVE-2026-5435) | `libc6` `2.41-12+deb13u3` | Concerns deprecated DNS printing functions `ns_printrr`, `ns_printrrf`, and `fp_nquery`. None is imported; normal hostname resolution does not print DNS records through them. |
| [CVE-2026-85091](https://security-tracker.debian.org/tracker/CVE-2026-85091) | `zlib1g` `1:1.3.dfsg+really1.3.1-1+b1` | Concerns nonblocking gzip writes. The binary links only libc/libm/libgcc/the loader, does not load zlib, and provides no gzip-writing interface. TLS uses Rustls. |

### Debian 13 digest update review

Re-reviewed on 2026-09-21 for distroless digest
`54df941ed0d06a1bd95ef5e0ce391fd8d9f94b64782dc9a60062727849ee3f97`
and `libc6` `2.41-12+deb13u4`. Owner and tracking remain `ggaddy` / AUD-07;
the **2026-10-08** review deadline is unchanged.

The updated image no longer reports CVE-2026-5450 or CVE-2026-5928. Its two
unsuppressed High findings concern these interfaces:

| Finding | Package/version | Exposure review |
| --- | --- | --- |
| [CVE-2026-5435](https://security-tracker.debian.org/tracker/CVE-2026-5435) | `libc6` `2.41-12+deb13u4` | Deprecated DNS-printing APIs `ns_printrr`, `ns_printrrf`, and `fp_nquery`. The release executable imports none of them. Normal hostname resolution is a different interface. |
| [CVE-2026-19499](https://security-tracker.debian.org/tracker/CVE-2026-19499) | `libc6` `2.41-12+deb13u4` | Buffer overflow in `strfmon` / `strfmon_l` monetary formatting with right-justified padding. The release executable imports neither interface; displayed currencies are formatted in the browser with `Intl.NumberFormat`. |

Debian lists both as vulnerable in trixie with `<no-dsa>` (minor issue); fixes
are listed for unstable, not the supported Debian 13 base. These are scoped
applicability exceptions, **not patched packages**. No severity threshold or
fix-state filter is relaxed. The existing exact-version `deb13u3` exceptions
remain for the weekly scan of the previously published image until that image
is replaced. The unchanged zlib exception still applies to the new image.

`scripts/verify_runtime.py` extracts the exact image's release executable and
uses `readelf` to reject imports of the above APIs
and linked libraries outside the reviewed libc/libm/libgcc/loader set. This
keeps future dependency changes from silently invalidating the import review;
it is not a general proof that a shared library is free of vulnerable code.
The executable does import `dlopen`/`dlsym` (bundled SQLite includes
`unixDlOpen`), so the import check does not prohibit all runtime loading.
Application code does not enable SQLite extension loading or expose arbitrary
SQL, plugin paths, monetary-format strings, or DNS-printing interfaces.
Runtime/release CI runs this check before the image scan. Maintainers also
must reassess exposure on runtime changes and remove exceptions when a
supported image fixes or removes the affected packages.

`.grype.yaml` keeps reviewed findings visible in scan output and matches the
CVE, exact binary package version, and package type. Other findings remain
unsuppressed; no blanket `only-fixed` or OS exclusion is used.

### October 2026 release review

Re-reviewed on 2026-10-10 for the UI release. Owner: `ggaddy`; tracking:
AUD-07 in [the audit](../archive/security-audit-2026-09.md). Review before **2026-11-10**;
`scripts/check_image_exceptions.py` enforces this deadline. Remove exceptions
when supported packages fix the findings, and reassess on runtime changes.

The previous pinned distroless image contains `libssl3t64`
`3.5.7-1~deb13u2`, with four High findings fixed in `3.5.7-1~deb13u3`.
The updated Debian 13 nonroot image index is pinned to
`e792ab3d241a468a4fd7519ddbbebe66b49b5f365771716ea688ad40b6c6f1c2`;
its amd64 manifest is
`20afe6a70f2565277b704cc17289cb557f353a3619f6350f52a2317106598df4`.
Grype 0.118.0 with its 2026-10-10 database no longer reports those four High
OpenSSL findings in this image. They are not excepted.

Debian still lists [CVE-2026-5435](https://security-tracker.debian.org/tracker/CVE-2026-5435)
and [CVE-2026-19499](https://security-tracker.debian.org/tracker/CVE-2026-19499)
against trixie's `libc6` `2.41-12+deb13u4`, and
[CVE-2026-85091](https://security-tracker.debian.org/tracker/CVE-2026-85091)
against the retained zlib version. The existing exact-version exceptions remain:
the release executable imports none of the affected DNS-printing or monetary
formatting functions and does not link zlib. Old `deb13u3` exceptions are removed;
the deployed v2.9.1 image and new candidate both use `deb13u4`.

Two new advisories are attributed to each of `gcc-14-base`, `libgcc-s1`,
`libgomp1`, and `libstdc++6`, all at version `14.2.0-19`:

| Finding | Exposure review |
| --- | --- |
| [CVE-2026-95619](https://security-tracker.debian.org/tracker/CVE-2026-95619) | Integer overflow in the C++ aligned allocation operator. The application uses Rust with C SQLite/ring dependencies, does not link `libstdc++` or `libgomp`, and imports no C++ symbols. The linked `libgcc_s` unwinding library does not implement the affected C++ allocation operator. |
| [CVE-2026-102010](https://security-tracker.debian.org/tracker/CVE-2026-102010) | Use-after-free in the libstdc++ binary-heap priority queue's `erase_if` implementation. No application or dependency code uses this C++ container; no C++ runtime is linked. |

Debian reports no supported trixie fix for these two advisories; newer fixed
GCC packages are in unstable. `.grype.yaml` scopes each new exception to the
specific CVE, Debian binary package, and `14.2.0-19` version. Findings remain
visible and the High/Critical failure threshold remains unchanged.

Runtime verification inspects the exact image executable's imports and linked
libraries. The verification now
also rejects C++ mangled imports, in addition to rejecting linked libraries
outside libc/libm/libgcc/the loader. These checks support the applicability
review; they do not prove every shared-library or dynamically loaded code path
safe. SQLite extension loading remains disabled and no arbitrary plugin/SQL
interface is exposed.

### November 2026 gettext applicability review

Reviewed on 2026-11-01. Owner: `ggaddy`; tracking: AUD-07 and
[removal issue #40](https://github.com/ggaddy/bitcoin_price_tracker/issues/40).
The existing **2026-11-10** review deadline remains enforced.

The current image scan additionally reports
[CVE-2026-84243](https://security-tracker.debian.org/tracker/CVE-2026-84243)
against `libc6` `2.41-12+deb13u4`. Debian lists no fixed version for trixie
or unstable. The latest distroless `cc-debian13:nonroot` index checked on
November 1, `08476c244888bfb425bae1ae4dd7c17f093e972aab8426883d97f3c6f280f7c1`,
still contains that libc version, so updating the base cannot currently remove
this finding.

The advisory concerns gettext loading attacker-controlled message catalogs via
the `LANGUAGE` environment variable, with a non-C message locale. This HTTP
service does not accept client-supplied process environment, locale settings,
or catalog paths. It does not convert HTTP language headers into process
environment variables, use gettext localization, or run an SSH server.
The image now sets `LANG=C` and `LC_ALL=C`; runtime verification requires
`LC_ALL=C` and rejects gettext-family and text-domain imports in the exact
release executable. The existing native-library checks remain enforced.

`.grype.yaml` adds one applicability exception limited to this CVE, Debian
`libc6`, and the exact affected version. This retains vulnerable library code;
the import and locale checks mitigate exposure rather than patching glibc or
proving that every indirect library path is safe. Remove the exception when a
supported base fixes/removes the package, and reassess it if localization,
native dependencies, process-environment handling, or runtime settings change.
Other findings remain visible and the High/Critical threshold is unchanged.

### November 7, 2026 runtime advisory assessment

Reviewed on **2026-11-07 UTC** for `bitcoin_price_tracker-o6i`. Owner: `ggaddy`.
The machine-readable evidence (`runtime-review-2026-11-07.json`, archived in Git history)
records exact image identities, build-input and executable hashes, all findings,
vendor assessments, runtime verification, advisory checks, and commands. The
candidate was built from clean `origin/master` revision
`bcce713da4065b16b87a8676110d43aaea078e9f` in an isolated worktree; existing
edits in the original checkout were preserved. No production state was inspected.

**Strict image scanning fails.** Grype **0.118.0** (Syft **1.51.1**) refreshed
successfully to schema `v6.1.10`, built **2026-11-07T06:18:48Z**, archive SHA-256
`f90467f0e784f8f6dd04b9a53588851e4b6fb874a4171d9edc95e91502feda5a`.
Database age validation remained enabled. Each Linux/amd64 image reports the
same **45 package/advisory matches**: 13 High, 22 Medium, 3 Low, and 7 Negligible.
Twelve High matches use the existing exceptions; **CVE-2026-76844** is an
unaccepted High match. All three `--fail-on high` scans exit **2**, with
`discovered vulnerabilities at or above the severity threshold`. Both the
committed policy and the pre-existing local draft produce this result.

| Image | Exact identity |
| --- | --- |
| Local candidate, built with locked dependencies and the pinned Dockerfile | Podman manifest `sha256:1f691fa66f1c8262a35739d0d520be2a5bb63c073ba86f1bfa83fb2d5cf4a684`; configuration/image ID `sha256:213fc88222ea87536ac3fd7056f6150f02bdb370c5bca25dd3b79138b4f9d43d` |
| Published `latest`, still v2.9.7 at resolution | Registry manifest `sha256:e43323e73d6371a6c9b63781a76a61f4f90f97c24275611a644618dd10d120bc` |
| Latest supported distroless `cc-debian13:nonroot` | Index `sha256:08476c244888bfb425bae1ae4dd7c17f093e972aab8426883d97f3c6f280f7c1`; amd64 manifest `sha256:65af2e9e44e71de2df28245f6814301775d3ef04436b7d563f240d86fedf24aa` |

`podman save --format docker-archive` preserves the candidate's configuration
ID and filesystem. Grype's archive manifest identity is
`sha256:55dc26ba4cac500627eaaafe71bc13f45ea29e90f8b4f78b8500f807b34bd3c6`;
the evidence distinguishes it from the local Podman manifest.

The six existing advisory exceptions were reassessed individually:

| Advisory | Exact binary package/version | Assessment and removal tracking |
| --- | --- | --- |
| [CVE-2026-84243](https://security-tracker.debian.org/tracker/CVE-2026-84243) | `libc6` `2.41-12+deb13u4` | Trixie and unstable remain unfixed. Both application images use `LC_ALL=C`, `LANG=C`; their executables have no gettext/text-domain imports. HTTP cannot set process environment or catalog paths. Retain the existing matcher; `bitcoin_price_tracker-wbt`. |
| [CVE-2026-5435](https://security-tracker.debian.org/tracker/CVE-2026-5435) | `libc6` `2.41-12+deb13u4` | Trixie remains vulnerable with `<no-dsa>`; the unstable fix is `2.43-3`. Neither executable imports the affected deprecated DNS-printing functions. Retain; `bitcoin_price_tracker-w9n`. |
| [CVE-2026-19499](https://security-tracker.debian.org/tracker/CVE-2026-19499) | `libc6` `2.41-12+deb13u4` | Trixie remains vulnerable with `<no-dsa>`; the unstable fix is `2.43-5`. Neither executable imports `strfmon`/`strfmon_l`; currency display uses browser formatting. Retain; `bitcoin_price_tracker-w9n`. |
| [CVE-2026-85091](https://security-tracker.debian.org/tracker/CVE-2026-85091) | `zlib1g` `1:1.3.dfsg+really1.3.1-1+b1` | **A supported trixie-security fix now exists:** `1:1.3.dfsg+really1.3.1-1+deb13u1`, recorded in [DSA-6613-1](https://security-tracker.debian.org/tracker/DSA-6613-1). The latest distroless tag still contains the old package. Neither executable links zlib or exposes gzip writes. Retain only for the existing affected images pending fix/removal; `bitcoin_price_tracker-dd1`, `bitcoin_price_tracker-he8`. |
| [CVE-2026-95619](https://security-tracker.debian.org/tracker/CVE-2026-95619) | Each of `gcc-14-base`, `libgcc-s1`, `libgomp1`, `libstdc++6` at `14.2.0-19` (four matches) | Trixie GCC 14 remains vulnerable with `<no-dsa>`; unstable fixes it in `14.4.0-3`. Neither executable imports C++ symbols or links libstdc++/libgomp; the linked unwinder does not implement the affected C++ allocation operator. Retain; `bitcoin_price_tracker-hcw`. |
| [CVE-2026-102010](https://security-tracker.debian.org/tracker/CVE-2026-102010) | The same four GCC binary packages at `14.2.0-19` (four matches) | Trixie remains vulnerable with `<no-dsa>`; unstable fixes it in `14.4.0-3`. No C++ priority-queue `erase_if` path, C++ imports, or libstdc++/libgomp linkage is used. Retain; `bitcoin_price_tracker-hcw`. |

The new [CVE-2026-76844](https://security-tracker.debian.org/tracker/CVE-2026-76844)
also affects the old zlib package. Its stale-buffer overflow follows failed gzip
writes, including blocking descriptor failures; versions before 1.3.1.2 require
a subsequent `gzclearerr()` call. The earlier nonblocking-write rationale must
not be used to automatically waive this different advisory. Debian lists the
same supported security update as its fix. Grype's captured database still
reports no fixed version, so vendor evidence and image contents must both be
checked. Updating only to the currently resolved distroless digest removes
neither zlib finding. `bitcoin_price_tracker-he8` tracks a supported fix/removal
and a fresh exact-image scan; no new exception is added.

Full `verify_runtime.py` checks pass on both exact application images, including
non-root/read-only operation, quote serving, persistence, health failure/recovery,
bind mounts, shutdown, and native/locale guards. Their executables are identical
(SHA-256 `7ecaaffb67799c11360bfa27e5436f44e5d19e48e7dca7f28e6f8748356d0b21`)
and link only libc, libm, libgcc_s, and the loader. Bundled C SQLite/ring and
Rustls remain the native/TLS dependencies; SQLite extension loading is not
enabled. `dlopen`/`dlsym` imports remain, so these guards do not establish the
safety of every indirect native path or patch the affected libraries.

No matcher, image pin, threshold, or review deadline changes in this assessment.
The committed policy still expires **2026-11-10**. The original checkout contains
a pre-existing uncommitted **2026-12-02** draft, preserved separately; that draft
does not change the committed deadline. Boundary checks confirm each policy
fails on and after its own deadline. The outstanding full review
`bitcoin_price_tracker-fmq` remains open pending the zlib remediation; this
assessment is not a renewal. `cargo-audit` **0.22.2** with `--deny warnings`
(verified official binary, 207 dependencies) and `npm audit --audit-level=low`
pass with no accepted advisories. CI gates and suppressed-finding visibility
remain unchanged. No image was published and no production rollout occurred.

### November 7, 2026 zlib remediation

Local remediation for `bitcoin_price_tracker-he8` and `bitcoin_price_tracker-dd1`.
Owner: `ggaddy`. The remediation evidence (`zlib-remediation-2026-11-07.json`, archived in Git history)
records the exact candidate, scan results, package-file comparison and controls.
This subsection supersedes the earlier assessment's local-candidate failure;
that historical image and its evidence are preserved.

The latest supported distroless digest still includes the affected zlib package.
Debian's trixie-security backport `1:1.3.dfsg+really1.3.1-1+deb13u1` is available
and its archive checksum was verified through signed Debian security indexes.
However, Grype's current database still reports both zlib High advisories against
that backport. No exception or scanner-database modification is used to bypass
this discrepancy.

The service uses Rustls and does not need OpenSSL or zlib. `libcrypto.so.3` from
the base's unused `libssl3t64` package is its only retained ELF consumer of
`libz.so.1`. The Dockerfile therefore removes both complete packages from an
intermediate root filesystem and copies that filesystem into `scratch`. It
checks the reviewed original package versions, verifies their owned files using
the base's checksum manifests, and removes the actual libraries, engines,
symlink, documentation and package metadata. A `readelf` check rejects any
remaining shared-library dependency on libz, libssl or libcrypto. A base package
change fails the recipe and requires review; removal is not applied blindly to
a future base version. The final image contains no earlier untrimmed base layer.

The filesystem comparison confirms **22 package entries removed**, **1,737 entries
unchanged**, and no added or changed entries, excluding container-generated
hosts/hostname/resolver files. The executable and CA bundle remain byte-identical;
the reviewed imports, linked libraries, user, environment, health check, command
and shutdown signal remain intact. Runtime verification now independently
exports the exact image filesystem and rejects leftover OpenSSL/zlib files.

The Linux/amd64 candidate `localhost/btc-zlib-remediation:20261107` has image ID
`sha256:699e495afd0b19d039bbb6fd010a8e7f3952976a1b79fbf827e02f1ac5e6880f`
and Podman manifest
`sha256:e3da2f2695e8503987ae512237a84a7b06badff2741d267bb769908b84ff60d5`.
Its Docker-archive scan manifest is
`sha256:8d690d5197d00a8d08df42110613f89703a4f2b21925075232e909785345bb49`.
Grype 0.118.0 with the unchanged November 7 database passes `--fail-on high`
with **exit 0**: 42 total matches, comprising **11 existing suppressed High**,
21 Medium, 3 Low and 7 Negligible. Neither `zlib1g` nor either zlib advisory
appears. The CVE-2026-85091 matcher is removed; no matcher is added or broadened.
The remaining five advisories retain their earlier exact package/version
assessments and removal tracking. Suppressed findings remain visible, the
High/Critical threshold stays strict, and the deadline remains **2026-11-10**.

Full exact-image runtime verification passes. The original image fails the new
filesystem guard. A temporary control policy omitting only CVE-2026-84243 makes
the remediated image's strict scan fail with exit 2 on that real High finding.
Pinned Rust 1.85.1 formatting and Clippy pass; Rust tests report 109 passed and
one optional Selenium test ignored. Strict RustSec and npm audits pass without
exceptions. No dashboard code changed.

Published `latest` still resolves to v2.9.7 manifest
`sha256:e43323e73d6371a6c9b63781a76a61f4f90f97c24275611a644618dd10d120bc`.
It still contains the old packages and fails the reduced policy with exit 2 on
both CVE-2026-76844 and CVE-2026-85091. The weekly published-image check must
continue reporting that failure until an authorized release replaces the image;
`bitcoin_price_tracker-31u` tracks that follow-up. The broader review
`bitcoin_price_tracker-fmq` remains open. No exception deadline is renewed, and
this local remediation does not publish an image or establish a production rollout.

### November 7, 2026 complete runtime library audit

Follow-up for `bitcoin_price_tracker-yhq`, based on merged PR #44 revision
`64ce88c`. Owner: `ggaddy`. The machine-readable library audit (`runtime-libraries-2026-11-07.json`, archived in Git history)
records the complete before/after ELF inventory, package removal, retained
dependency graph, image identities, hashes, verification and scanner controls.

The PR #44 image still had **277 shared-library ELF files**. Three entire unused
packages are now removed: `libstdc++6` and `libgomp1` `14.2.0-19`, and `libzstd1`
`1.5.7+dfsg-1`. Unused libc compatibility, debugger/profiler, legacy NIS/NSS,
vector-math and charset-conversion modules/tables are also removed. The new
image contains the application and exactly these **four native libraries**:

| Library | Why retained |
| --- | --- |
| `libc.so.6` | C runtime, allocator/threading and built-in host-file/DNS lookup |
| `libm.so.6` | Directly linked numerical operations, including bundled SQLite |
| `libgcc_s.so.1` | Directly linked Rust/GCC stack unwinding support |
| `ld-linux-x86-64.so.2` | ELF interpreter and transitive dependency of all three libraries |

This is a reviewed direct/transitive dependency closure, with additional review
of indirect loading. In the pinned glibc 2.41 implementation,
[files and DNS NSS backends are built into libc](https://github.com/bminor/glibc/blob/glibc-2.41/nss/nss_module.c).
The image now explicitly configures `hosts: files dns` and `files` for other NSS
databases, eliminating configurations referring to removed compat/NIS/database
plugins. The release imports no iconv, gettext or locale-selection interfaces;
`LC_ALL=C` remains required. Rust handles UTF-8 and SQLite uses its bundled
encoding code. SQLite extension loading is not enabled or exposed. Future
localization, NSS backends, native plugins or dependency changes require review;
the release still imports `dlopen`/`dlsym`, so no general claim about arbitrary
dynamic-loading configurations is made.

`scripts/prune_runtime.py` checks reviewed package versions and owned-file
checksums, removes complete unused packages, and derives the retained ELF
dependency graph from the release executable/interpreter. Unexpected native
dependencies fail the build. It removes other ELF and gconv files, keeps the
`libc6` package identity/version and updates its owned-file manifest to describe
the trimmed package accurately. `libgcc-s1` and its `gcc-14-base` dependency and
licensing remain. The final image has no untrimmed earlier layer.

Against the PR #44 image, **273 shared libraries** and **308 filesystem entries**
are removed. Only NSS configuration and the libc ownership manifest change;
**1,427 entries remain unchanged**, including the executable and CA bundle.
The uncompressed image falls from **30,288,199 to 16,589,125 bytes (45.2%)**.
The Linux/amd64 candidate is `localhost/btc-runtime-minimal:20261107`, image ID
`sha256:d7fdd901cfadcfe85536ec167ad86839ab4c5e3f6e36fd9f54e633ea967ff2a0`,
Podman manifest `sha256:a3cdda5cb59fda10affd2488f13b0e3c0b72ff4d11f0cf4918ee2fe37e68e4ea`.
Other architectures were not runtime-tested in this review.

Full exact-image application/runtime verification passes and independently
requires the five-ELF inventory and built-in NSS configuration. The older PR #44
image fails that guard on a gconv module. A separate helper using the production
client builder and locked dependencies runs inside the immutable candidate
image against isolated loopback fixtures: host-file lookup, DNS A/AAAA queries, trusted
Rustls HTTPS, certificate-name rejection and untrusted-CA rejection all pass.
After these operations `/proc/self/maps` contains only the four retained native
libraries. The helper and private CA are not included in the release image.
Both ordinary CI and release checks now enforce this network verification.

The four exact CVE-2026-95619/CVE-2026-102010 matchers for removed `libstdc++6`
and `libgomp1` are deleted. Grype 0.118.0 with the November 7 database passes
`--fail-on high` with exit 0: **32 total matches**, comprising **7 retained High**,
15 Medium, 3 Low and 7 Negligible. Remaining High matches are the three libc
interfaces and two GCC-source advisories attributed to each of the retained
`libgcc-s1`/`gcc-14-base` packages; their existing applicability assessments and
removal tracking remain. No matcher is added or broadened. A temporary control
omitting only CVE-2026-84243 fails with exit 2 on that real High finding.
Suppressed findings stay visible and the **2026-11-10** deadline is unchanged.

Pinned formatting/Clippy and 109 Rust tests pass (one optional Selenium test
ignored), as do strict RustSec/npm audits. Published `latest` still resolves to
v2.9.7 digest `sha256:e43323e73d6371a6c9b63781a76a61f4f90f97c24275611a644618dd10d120bc`;
it remains affected and fails the reduced strict policy until an authorized
release replaces it. `bitcoin_price_tracker-31u` tracks that release and
`bitcoin_price_tracker-fmq` remains open. No image was published or deployed.

### November 10, 2026 dependency and native-library refresh

Reviewed on **2026-11-10 America/Chicago** for `bitcoin_price_tracker-qf0`.
Exact candidate evidence (`dependency-upgrades-2026-11-10.json`, archived in Git history)
records the build inputs, image and ELF hashes, imports, package findings,
scanner database, and validation commands. This review covers the local
Linux/amd64 upgrade candidate; it does not renew exception deadlines or establish
published-image or deployment state.

The refresh uses Rust **1.99.1**, Reqwest **0.13.5**, Rusqlite **0.41.1**, and
Thirtyfour **0.38.1**, with 100 locked Cargo package entries updated. Bundled
`libsqlite3-sys` **0.39.1** supplies SQLite **3.54.1**, fixing
[RUSTSEC-2026-0459](https://rustsec.org/advisories/RUSTSEC-2026-0459.html).
Strict RustSec and npm audits pass with no exceptions. Playwright **1.65.0**,
Node **26.13.0** LTS, Selenium **4.52.0-20261101**, Kache **2.0.0**, and the
Python **3.15.0** verification helper are also validated. Axum still requires
exactly Matchit 0.8.4; Cargo cannot select 0.8.6 under that upstream constraint.
Cybercore CSS 0.3.0 remains the current stable release.

The supported distroless base is updated to index
`sha256:cc66d222f0a7ec996b78a99fe76a969bc80b539a5016ad866c14d1949bc6d0ab`.
It contains the [DSA-6613-1](https://security-tracker.debian.org/tracker/DSA-6613-1)
zlib fix; the exact-version pruning guard now recognizes that reviewed package.
The final image still removes zlib, OpenSSL, C++/OpenMP, compression and unused
libc modules. Reqwest now uses Rustls with statically linked AWS-LC and platform
certificate verification. The final executable and DNS/TLS helper still load only
libc, libm, libgcc_s and the loader. Both exact-image verifiers pass, including
private-CA acceptance, hostname/untrusted-CA rejection, native imports, locale,
NSS, persistence, non-root isolation and shutdown.

AWS-LC adds fixed-format integer `sscanf` calls for process CPU-capability
settings; HTTP cannot set those environment values or format strings. Its weak
`OPENSSL_memory_*` allocator hooks do not introduce a dynamic OpenSSL dependency.
No gettext, monetary-formatting, DNS-printing, charset/locale or C++ imports
appear. SQLite extension loading stays disabled; `dlopen`/`dlsym` remain, so the
checks do not prove all indirect native paths safe. Current Debian records still
offer no trixie fix for the retained libc/GCC findings. Their previously reviewed
exposure conditions remain unchanged in the new executable.

Grype **0.121.3**, with its valid November 10 database, reports **34 matches**:
seven existing suppressed High matches, 13 Medium, five Low and nine Negligible.
The strict `--fail-on high` scan passes using the unchanged seven matchers. A
control scan removing only the gettext exception fails on that High finding.
No exception is added or broadened. The separate deadline checker still fails
with `Image advisory review expired on 2026-11-10`; the renewal in
[PR #46](https://github.com/ggaddy/bitcoin_price_tracker/pull/46), tracked by
`bitcoin_price_tracker-51c`, must be integrated before CI/release can pass that
gate. No image was published or deployed.

### November 10, 2026 full exception renewal

Reviewed **2026-11-10 America/Chicago** for `bitcoin_price_tracker-51c`. Owner for
each of the **seven retained matchers**: `ggaddy`. Review again before
**2026-12-07**, tracked by `bitcoin_price_tracker-12z`. The
renewal evidence (`exception-renewal-2026-11-10.json`, archived in Git history) records current
vendor-page hashes, exact image identities, package versions, native symbols,
scans and controls. This refreshes the earlier renewal proposed in
[PR #46](https://github.com/ggaddy/bitcoin_price_tracker/pull/46) for the upgraded
dependencies and current published image. It supersedes the expired November 10
review date locally; remote policy changes require integration.

The candidate is the exact image validated by the preceding dependency review,
configuration `sha256:486e20ec619a7b86117d95599b95d4b6ea6ccf843bd0ae3255c7bb8727fd1018`.
Its build-input hashes still match the worktree. Published `latest` is v2.9.9,
source `37901b2`, registry digest
`sha256:619130f6b8d2eab310bd0a93fd63e8adf61a37785e00374a876a2c0b9079f25f`.
Both images ship exactly five ELF files: the application and four native
libraries. All four library hashes match between these images. The application
executables differ because the candidate includes the dependency upgrades.

Fresh Debian evidence still offers no supported trixie fix for the five
advisories below. The latest supported distroless base is already the candidate's
pinned index `sha256:cc66d222f0a7ec996b78a99fe76a969bc80b539a5016ad866c14d1949bc6d0ab`;
its retained libc/GCC versions match the published image. A base-digest update
cannot currently retire these seven matches. Each existing applicability decision
is retained after inspecting both images:

| Advisory | Exact binary package/version | Exposure, mitigation and removal tracking |
| --- | --- | --- |
| [CVE-2026-84243](https://security-tracker.debian.org/tracker/CVE-2026-84243) | `libc6` `2.41-12+deb13u4` | Trixie and unstable remain unfixed. Gettext remains in libc, but neither application imports gettext/text-domain or locale-selection functions. `LANG=C` and `LC_ALL=C` remain enforced; HTTP cannot set process environment or catalog paths. Retain; `bitcoin_price_tracker-wbt` / GitHub #40. |
| [CVE-2026-5435](https://security-tracker.debian.org/tracker/CVE-2026-5435) | `libc6` `2.41-12+deb13u4` | Trixie remains `<no-dsa>`; unstable fix `2.43-3`. No affected DNS-printing imports or exports occur in the shipped ELF files; `libresolv` is absent. Built-in files/DNS fixtures pass. Retain the source-attributed match; `bitcoin_price_tracker-w9n`. |
| [CVE-2026-19499](https://security-tracker.debian.org/tracker/CVE-2026-19499) | `libc6` `2.41-12+deb13u4` | Trixie remains `<no-dsa>`; unstable fix `2.43-5`. Monetary-formatting code remains in libc, but neither application imports it or accepts native monetary-format strings. Currency rendering uses browser `Intl`. Retain; `bitcoin_price_tracker-w9n`. |
| [CVE-2026-95619](https://security-tracker.debian.org/tracker/CVE-2026-95619) | `gcc-14-base` `14.2.0-19` | Trixie remains `<no-dsa>`; unstable fix `14.4.0-3`. The package supplies documentation/licensing, not the affected C++ aligned allocation implementation. Retain the source-attributed match; `bitcoin_price_tracker-hcw`. |
| [CVE-2026-95619](https://security-tracker.debian.org/tracker/CVE-2026-95619) | `libgcc-s1` `14.2.0-19` | Same vendor status. The retained library implements unwinding, not C++ aligned allocation. Neither image has C++ imports/exports, libstdc++ or libgomp. Retain; `bitcoin_price_tracker-hcw`. |
| [CVE-2026-102010](https://security-tracker.debian.org/tracker/CVE-2026-102010) | `gcc-14-base` `14.2.0-19` | Trixie remains `<no-dsa>`; unstable fix `14.4.0-3`. The documentation-only package supplies no affected libstdc++ binary-heap `erase_if` code. Retain the source-attributed match; `bitcoin_price_tracker-hcw`. |
| [CVE-2026-102010](https://security-tracker.debian.org/tracker/CVE-2026-102010) | `libgcc-s1` `14.2.0-19` | Same vendor status. The unwinder contains no affected C++ container implementation; no C++ runtime or application code path uses it. Retain; `bitcoin_price_tracker-hcw`. |

Grype **0.121.3** confirms its valid November 10 database is still current.
Candidate and published scans both pass the original policy: **34 matches** each,
including seven existing suppressed High matches, 13 Medium, five Low and nine
Negligible. There are no unaccepted High/Critical findings. The untrimmed base
still fails on four additional High matches in removed C++/OpenMP packages;
their exceptions are not restored. Each of seven independent controls removing
one retained matcher fails on exactly that package/advisory. Renewed-policy scans
produce the same findings; matcher bodies, visibility and thresholds are unchanged.

The candidate's completed runtime/DNS/TLS checks are reused only after verifying
its exact image identity and every build-input hash. Both suites are freshly run
against the published digest and pass, including certificate rejection and the
four-library inventory. Both executables lack the guarded gettext, monetary,
DNS-printing, charset/locale and C++ imports. C locale, built-in NSS and disabled
SQLite extension loading remain required. Libc retains affected code and the
executables retain `dlopen`/`dlsym`; this remains a bounded applicability review.
Only Linux/amd64 was runtime-tested; positive IPv6 transport was not exercised.
Strict RustSec/npm scans pass for the upgraded source dependencies; this does not
establish that previously published application dependencies have been upgraded.

The **December 7** date preserves the earlier proposed renewal deadline, leaving
27 days after this refresh. It follows the completed vendor and exact-image
review, passing scans before the date change, and enforced exposure guards.
Review sooner on supported fixes, new advisories, or native/runtime/locale/NSS
changes, and remove obsolete matchers promptly. Deadline controls still pass
before expiry and fail on/after expiry or when the review date is absent. This
changes policy and documentation only; no image was published or deployed.

### December 5, 2026 dependency refresh and exception renewal

Reviewed **2026-12-05 America/Chicago** for `bitcoin_price_tracker-12z` alongside
the December dependency refresh and review of open Dependabot PRs (#64, #65, #67,
#68). Owner for retained matchers: `ggaddy`. Review again before **2027-01-05**,
tracked by `bitcoin_price_tracker-cr4`. The structured evidence (`exception-renewal-2026-12-05.json`, archived in Git history)
recorded the December 5 scans and controls.

The dependency refresh upgrades Rust to **1.100.1** (builder digest
`sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85`), updates
25 locked Cargo packages (including `hyper` **1.13.0**, `thirtyfour` **0.38.3**,
`rustls` **0.23.48**, `rustls-webpki` **0.103.17**, `http` **1.6.0**, `bytes`
**1.12.2**, `mio` **1.2.5**, and `zeroize` **1.9.2**; `matchit` remains `0.8.4`
under `axum 0.8.9`), upgrades Playwright to **1.65.2**, Node.js in CI to
**26.14.0** LTS, Grype to **v0.122.1**, Kache to **2.5.0**, Python verification
helper to **3.15.2-slim-bookworm**, Selenium smoke image to **4.54.0-20261124**,
and SHA-pinned GitHub Actions (`actions/setup-node` `v7.2.0`,
`anchore/scan-action` `v7.4.3`, and `kunobi-ninja/kache-action` `v1`). Strict
RustSec (`cargo +1.100.1 audit --deny warnings`) and npm (`npm audit --audit-level=low`)
scans pass with zero advisories.

The supported Debian 13 distroless base updates to index
`sha256:46bae1955087b0be4992274c775bbc94896c664fad4a45c0ab0cbbb6d4cf47ea`
(amd64 manifest `sha256:6c6e6620ee6071f8b84af860e1833440575a87d3c6337dde55dd0c2acdd2648d`).
It upgrades `libc6` to **`2.41-12+deb13u5`**, `base-files` to `13.8+deb13u8`, and
retired base packages `libssl3t64` (`3.5.10-1~deb13u1`) and `libzstd1`
(`1.5.7+dfsg-1+deb13u1`), which [scripts/prune_runtime.py](../../scripts/prune_runtime.py)
continues to verify and remove. Fresh Debian Security Tracker records confirm
`glibc 2.41-12+deb13u5` fixes both **CVE-2026-5435** and **CVE-2026-19499** (along
with 12 Medium/Low `libc6` CVEs). `CVE-2026-84243` remains unfixed in trixie
(fixed in forky/sid `2.43-8`), and `CVE-2026-95619` / `CVE-2026-102010` remain
unfixed in trixie `gcc-14` `14.2.0-19` (fixed in sid `14.4.0-3` / `14.4.0-6`).

Candidate config `sha256:09b40ce3a87809ecb0378ce3db9c94768dededb6127ad11c698e147dff4be657`
and published `v2.11.0` (`latest`, source `b1f8d51`, registry digest
`sha256:68b10dc03e0838f5c894e4bf82fcf9e1d017d1b684ed30befc87a3d086ef15fc`) both
retain exactly five ELF files (the application plus `libc`, `libm`, `libgcc_s`,
and the dynamic loader) and pass AUD-07 native import/library checks and isolated
DNS/Rustls TLS verification (`verify_runtime_network.py`). The docker-format
candidate passes full `verify_runtime.py` (including `LC_ALL=C`, non-root
`10001:10001`, healthcheck, persistence, and shutdown); full `verify_runtime.py`
on the published OCI manifest stops at the Docker `HEALTHCHECK` metadata check
because the published OCI config omits Docker-format healthcheck metadata.

Grype **v0.122.1** (2026-12-05 DB `v6.1.10`) reports **28 matches** on the
candidate image (5 suppressed High, 10 Medium, 4 Low, 9 Negligible) — down from
**42 matches** (7 suppressed High, 19 Medium, 7 Low, 9 Negligible) on published
`v2.11.0`. No new High/Critical findings appear on either image. The untrimmed
distroless base still fails `--fail-on high` on four additional High findings in
removed `libstdc++6` and `libgomp1`. Three transitional exact-version `libc6`
`2.41-12+deb13u4` matchers (`CVE-2026-84243`, `CVE-2026-5435`, `CVE-2026-19499`)
remain in [.grype.yaml](../../.grype.yaml) strictly for weekly scans of published
`v2.11.0` until a `deb13u5` release replaces `latest` (`bitcoin_price_tracker-w9n`,
`bitcoin_price_tracker-cr4`). All eight independent single-matcher removal
controls fail on their exact `(CVE, package, version)` pair, and all deadline
boundary controls (`2027-01-04` pass; `2027-01-05`, `2027-01-06`, and missing date
fail) pass. No image was tagged, published, or deployed.

### December 18, 2026 dependency refresh and exception renewal

Reviewed **2026-12-18 America/Chicago** for `bitcoin_price_tracker-bmn` alongside
the December dependency refresh superseding open Dependabot PRs (#71, #72, #73,
#74, #75, #76). Owner for retained matchers: `ggaddy`. Review again before
**2027-01-18**, tracked by `bitcoin_price_tracker-wvo`. Full structured evidence
is recorded in
[exception-renewal-2026-12-18.json](exception-renewal-2026-12-18.json).

The dependency refresh keeps Rust **1.100.1** (refreshing the builder digest to
`sha256:348bbd81d9ca743b08e1093f830fb4c0460cedbf34e99689bb8f68872a33efd8`),
updates 37 locked Cargo packages (including `httpdate` **1.0.4**, `hyper`
**1.13.1**, `hyper-util` **0.1.22**, `rusqlite` **0.44.0** / `libsqlite3-sys`
**0.41.0**, `serde` **1.0.230**, `serde_json` **1.0.157**, `tokio` **1.54.2**,
`tracing` **0.1.45**, `tracing-subscriber` **0.3.24**, `rustls` **0.23.49**,
`aws-lc-rs` **1.20.0**, `aws-lc-sys` **0.48.0**, `hyper-rustls` **0.27.11**,
`indexmap` **2.15.0**, `socket2` **0.6.7**, and `mio` **1.2.6** while removing 5
unused transitive crates; `matchit` remains `0.8.4` under `axum 0.8.9`),
upgrades Playwright to **1.66.1**, Node.js in CI to **26.15.1** LTS, Grype to
**v0.124.0**, Kache to **2.5.1** (and `kunobi-ninja/kache-action` to latest
`v1`), Python verification helper to **3.15.3-slim-bookworm**, and Selenium
smoke image to **4.55.0-20261212**. Strict RustSec
(`cargo audit --deny warnings`) and npm (`npm audit --audit-level=low`) scans
pass with zero advisories.

The supported Debian 13 distroless base updates to index
`sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd`
(amd64 manifest
`sha256:c1d567fe26771fdc8e105374fd74518b8c0b0835854e50002155f8bf0c5b3136`),
upgrading `libc6` to **`2.41-12+deb13u6`** while keeping retired base packages
unchanged (`libssl3t64`, `zlib1g`, `libstdc++6`, `libgomp1`, `libzstd1`). Fresh
Debian Security Tracker records confirm `glibc 2.41-12+deb13u6` fixes both
**CVE-2026-84243** (`gettext` `LANGUAGE`) and **CVE-2026-136270**
(`OUTPUT_CHARSET` `AT_SECURE`), retiring the active `libc6 2.41-12+deb13u5`
matcher for `CVE-2026-84243`. Two newly published glibc advisories —
**CVE-2026-146837** (`catopen` `LANG` path traversal, GLIBC-SA-2026-0035, open
across all Debian suites, `nodsa` in trixie) and **CVE-2026-146838** (`CP1255`
`MB_CUR_MAX` overflow in `wcrtomb`/`wcsrtombs` for `yi_US` locale,
GLIBC-SA-2026-0036, fixed in sid `2.43-10`, `nodsa` in trixie) — are verified
non-applicable: both candidate and published images ship zero `gconv`/locale
files, zero setuid/setgid entries, `LANG=C` and `LC_ALL=C`, and zero `catopen`/
`wcrtomb`/`wcsrtombs`/`gettext`/`iconv`/`setlocale` imports.
[scripts/verify_runtime.py](../../scripts/verify_runtime.py) is extended to
mechanically enforce `LANG=C`, zero `gconv`/`CP1255`/`CP1258`/setuid entries,
and blocked `catopen` and multibyte conversion symbols. `CVE-2026-95619` and
`CVE-2026-102010` remain unfixed in trixie `gcc-14` `14.2.0-19`.

Candidate config `sha256:e7358e3e331911718a8e1d708b8d10c85c4a8e01d5675c7224a5e49d7d4c9036`
and published `v2.11.0` (`latest`, registry digest
`sha256:68b10dc03e0838f5c894e4bf82fcf9e1d017d1b684ed30befc87a3d086ef15fc`) both
retain exactly five ELF files and pass isolated DNS/Rustls TLS verification
(`verify_runtime_network.py`); the candidate passes full `verify_runtime.py`.

Grype **v0.124.0** (2026-12-18 DB `v6.1.11`) reports **25 matches** on the
candidate image (6 suppressed High, 6 Medium, 4 Low, 9 Negligible) — down from
28 total / 10 Medium on `deb13u5` — and **47 matches** (10 suppressed High, 19
Medium, 9 Low, 9 Negligible) on published `v2.11.0`. The untrimmed distroless
base fails `--fail-on high` on four additional High findings in removed
`libstdc++6` and `libgomp1`. Six transitional exact-version `libc6`
`2.41-12+deb13u4` matchers (`CVE-2026-84243`, `CVE-2026-5435`,
`CVE-2026-19499`, `CVE-2026-136270`, `CVE-2026-146837`, `CVE-2026-146838`)
remain in [.grype.yaml](../../.grype.yaml) strictly for weekly scans of
published `v2.11.0` until a `deb13u6` release replaces `latest`
(`bitcoin_price_tracker-w9n`, `bitcoin_price_tracker-wbt`,
`bitcoin_price_tracker-wvo`). All 12 independent single-matcher removal
controls fail on their exact `(CVE, package, version)` pair, and all deadline
boundary controls (`2027-01-17` pass; `2027-01-18`, `2027-01-19`, and missing
date fail) pass. No image was tagged, published, or deployed.


## Tracker edge policy — verified October 11, 2026 UTC

This is a historical snapshot, last verified October 11, 2026 UTC. Live edge
configuration and the deployed image were not rechecked during documentation
cleanup. The observations below concern host-scoped rules for `bitcoin.gaddy.it`,
not zone-wide settings or other applications. Supporting evidence is archived in
[audit-history.md](../archive/audit-history.md) and the `ggaddy/kube-lan-rke2` infrastructure repository.

- **Rate limit:** rule `7e89a32606894c9490a48470d9304473`, expression
  `http.host eq "bitcoin.gaddy.it"`, per IP, 100 requests per 10 seconds;
  block for 10 seconds. Verified a Cloudflare 429 with `Retry-After: 10` and
  recovery to 200. Shared NAT users share one budget (about 25 normally polling
  tabs before asset/news overhead); observe and tune before expanding traffic.
  [Cloudflare counters](https://developers.cloudflare.com/waf/rate-limiting-rules/)
  are edge-location scoped and can lag; this is an additional safeguard alongside
  bounded origin limits, not a distributed-attack or per-user fairness guarantee.
- **HSTS:** rule `235ef42287bd4136850326db027ec879`, expression
  `http.host eq "bitcoin.gaddy.it" and ssl`, sets
  `Strict-Transport-Security: max-age=86400`. The Kubernetes HTTPS route for
  `bitcoin.k8s.gaddy.it` adds the same header. Initial policy is one day without
  `includeSubDomains` or preload; confirm continued HTTPS availability before
  extending it. Verified on successful HTTPS responses; LAN HTTP has no HSTS.
- **Cache policy:** rule `b27d9d405aee4738a50b1e7b4d24bcb9` matches the public
  host, uses origin edge cache-control (bypass if absent) and respects origin
  Browser TTL. This removes the previous four-hour browser override. HTML and
  assets now return `no-cache`; APIs/health return `no-store` and edge BYPASS.
  Asset validators are weak, content-derived cache identifiers rather than
  integrity signatures. Conditional GET/HEAD return 304 when unchanged.

At that inspection, the edge changes were live while the RSS/ETag application
changes and increased polling budget awaited release/deployment. The later
[audit-history.md](../archive/audit-history.md) note records that follow-up as released and deployed in
v2.9.4, superseding the earlier “v2.9.3 remains deployed” checkpoint. Neither
historical observation establishes today's rollout or edge configuration.

For future rollouts, verify the actual deployed digest, public conditional asset
responses, rate-limit events, latency, memory, and shared-network false positives
in the infrastructure workflow. The nominal 1,000-viewer rate arithmetic is not
a tested throughput guarantee; subsequent local origin capacity testing is recorded in
[docs/load-testing.md](../load-testing.md).
