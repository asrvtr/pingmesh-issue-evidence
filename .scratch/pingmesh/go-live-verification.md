# Verification index: current operational state and historical evidence

This file has two parts. The top section is **current operational state** (22 December 2026);
everything below the divider is **historical verification evidence tied to the code SHA named in
that section**. Historical checks were not re-run on later commits, releases, or the deployed
binary, and must not be read as evidence for them. The operational handover is
[`.scratch/HANDOVER.md`](../HANDOVER.md).

## Current operational state (2026-12-22, main `f9944f5` / release `v0.5.0`)

### Merge and release history

- **PR #27 merged**, not open: merge commit
  `4a93e90fce09cf061ccd5e6f680b68a687ac134e` (2026-12-22T01:48:42Z; parents `bdcbf33` and
  `2649ad3`). Tested code SHA: `3789e3d2e16ff7993f5df254d7d14116e406dad8`; `2649ad3` was
  documentation only and the merge tree matches the PR head.
- **Release v0.3.0:** commit `4cd33d4e4a928b77d08b534dd604fe523d184ac3`, tag `v0.3.0`, published
  2026-12-22T01:55:11Z. The release was built manually in a clean Linux environment because
  `deploy/cut-release.sh` failed on macOS BSD sed.
- **Release v0.3.1:** merge `960bc459453d26537f9d99ce748071983f9cc603` (`b52fe88`, non-blocking
  `chronyc tracking`), release commit `a1c9dac96b96930ba5ae1687d851f09b1c83d089`, tag `v0.3.1`.
- **Release v0.3.2:** PR #33 merge
  `1632795c8734a522a92005ff6c3477ba7ad29dcd` (issue #32 closed; implementation `7cd2399`),
  release commit `d5cd19116512d2a77d6af06be8e3f58168f4880a`, tag `v0.3.2`.
- **Release v0.4.0:** merge `15439476ac5b1c6fa235fabaa5adfffa3f406d0e` of issue #25 host-state
  trace validation (reviewed code `2ef66260ab7bff387de9dcbef5ceedaf9925e1d8`), release commit
  `0c2e07297a93d5dfd52c4f7a32e90799abde52ee`, tag `v0.4.0`, tagged 2026-12-22T21:22:09Z (GitHub
  Release published 21:27:50Z). Adds the bounded additive `traces.host_state` snapshot and the
  Agent `firewall-applied` marker.
- **Release v0.5.0 (current main):** merge
  `5e9bdb61c0e4f5a94aed122f7ef645df88f55839` of
  `26593313ef0b39d3e5610647a1742bdea507d1a2`, release commit
  `f9944f53adc89a8885eb31ece8ad36b6540da3a0`, tag `v0.5.0`, tagged 2026-12-22T21:54:38Z (GitHub
  Release published 22:00:46Z). New automatic, manual and vendor-diagnostic traces use standard
  ICMP `mtr`; historical TCP rows remain readable. Decision recorded in ADR-0010 and ADR-0009's
  "Protocol decision after the control".

### Issue #25 host-state validation on current-main code (v0.4.0)

Recorded in `docs/adr/0009-packet-loss-investigation-record.md`, not in the historical STAMP
sections below:

- The exact host-state script at reviewed commit `2ef66260ab7bff387de9dcbef5ceedaf9925e1d8` was
  streamed over the real non-interactive Controller-to-Probe SSH path to all 33 Probes and exited
  successfully on all 33; median end-to-end time 2.236 s, maximum 7.604 s. Every Probe reported
  `nf_conntrack_max = 65536`, zero qdisc drops, and the expected tools on PATH. The
  `firewall-applied` generation was absent because the deployed Agents were still v0.3.2, so
  production marker validation remains a rollout check.
- The active idle-Probe control
  (`timeout 600 deploy/diagnose-pair pingmesh-deploy sea jnb --count 300 --family 4`) measured
  300/300 TCP handshakes and 0/300 ICMP loss in both directions, while TCP `mtr` reported 47%
  destination loss and a partial last-hop sample. Post-trace snapshots showed no new host drops
  or table-full events.
- All 33 raw snapshots encoded to 676–680 bytes (average 677.2 B), below the 4096-byte cap; the
  90-day projection from 15,150 traces/day was 0.923 GB uncompressed (5.585 GB hard cap upper
  bound). The reviewed tree built a static x86_64 ELF with SHA-256
  `0f6c5b1787d79bcb3314b765457c22480c8a2ea9d4e7ad59d14e9e188e9b8a38`. **No unreleased binary
  was installed** during this validation.
- The validation is for the code at `2ef6626`, which was merged as v0.4.0. No production trace
  containing `host_state` or upgraded Agent writing `firewall-applied` has been confirmed in
  repository evidence; that remains the post-rollout check.

### Canonical Probe-tuning validation (33/33)

On **2026-12-22 01:44:07-01:58:23Z**, the canonical installer was applied and verified on all 33
inventory Probes (inventory SHA-256
`8a55f242769dd0edef50b4d77b02851ea8a12a758424acd821d66fbe720555fd`) from clean
`/Users/asr/src/pingmesh-stamp-go-live` HEAD
`2649ad38285a4994990aca4f4c17345d7b190711`. Installed script hashes match current `main`
(`f9944f5`; no tuning script changes landed through v0.5.0):
`deploy/install-probe-tuning` `f2e0d90d...`, `deploy/probe-tuning.sh` `1dcde702...`,
`deploy/diagnose-pair` `41a003f0...`.

The commands were the `jnb` canary apply/check, fleet `deploy/install-probe-tuning ... --jobs 1`
apply and `--check`, independent bounded recheck with `/tmp/pingmesh-canonical-fleet-tuning/recheck.py`,
and a final independent read-only `--check` (33 `ok`, exit 0). Results:

- **33/33 Probes OK, 0 failures**; all 17 runtime sysctls exact, runtime `hashsize=32768`, and
  byte-exact persisted files on every Probe: sysctl
  `c463f9c0e515904834a375bfbfabf74d139d64c86622b59d8a1caa5a3e89bb97`, modprobe
  `677978f98f05770d0ef5576ac109d438a8a44bf175e714bf4b1695d13d2bc8a4`, modules-load
  `dd1a52e6a8cffaffd67a3e0948d5bdda84172d7610aadf1767ccd2393ebb8ead`.
- `nf_conntrack_count` 961-2576 of 65536; no new `nf_conntrack: table full` dmesg messages
  (pre-existing totals `itm` 13, `fra` 12, `sea` 7 unchanged; 0 elsewhere); no NIC drop/error
  increases; qdisc dropped/overlimit deltas 0. Informational only: `TcpExtLockDroppedIcmps`
  background increments totalling +26 on 11 hosts. **No Probe was rebooted.**

Exact historical log locations (2026-12-22 run):
`/tmp/pingmesh-canonical-fleet-tuning/01-apply-jnb.log`, `02-check-jnb.log`, `03-apply-fleet.log`,
`04-check-fleet.log`, `05-recheck.log`, `recheck.py`, `recheck-summary.md`/`.tsv`/`.json`,
`recheck/<metro>.txt` (33 per-host logs), `00-sha.txt`, `00-inventory-sha256.txt`, plus release
run evidence `12-gh-runs-1.json`, `12-release-run.json`, `13-release-assets.json`. The
pre-canonical ad-hoc baseline is historical: `/tmp/pingmesh-fleet-tuning/verification/*.txt` and
`/tmp/pingmesh-fleet-tuning/verification-summary.{json,md,tsv}` (2026-12-21T23:54-23:55Z).
These `/tmp` paths are not repository files; the workstation rebooted afterwards and they are not
present in the current workspace. A read-only
`deploy/install-probe-tuning pingmesh-deploy --jobs 1 --check` re-verifies the files and runtime
values without changing a host.

### Current deployment and remaining live work

- The last recorded production verification is **2026-12-22T15:50Z**, before v0.4.0 and v0.5.0
  were released: both Controllers and **all 33/33 Probes** ran `pingmesh 0.3.2 (export format 2)`.
  v0.3.0 (02:18Z) and v0.3.1 (03:51Z) were rolled out earlier and were superseded. No binary
  rollout was pending for `main` at that time; current `main` is now v0.5.0, and repository
  evidence records no production rollout or post-rollout verification of v0.4.0 or v0.5.0.
  **Remaining binary rollout:** v0.4.0 and v0.5.0 (and any later release), Controllers first then
  Probes. After rollout, confirm a newly stored production trace contains `host_state` and the
  upgraded Agent writes `firewall-applied` (ADR-0009). Old `v0.2.0` rollback was never executed
  and remains source/stub/CLI-tested only.
- **Live reboot persistence is unproven** (open issue #28): no Probe was rebooted; persisted files
  and module-load/sysctl ordering are correct by inspection/unit stubs. The exact approved-window
  canary runbook is `docs/runbooks/probe-tuning-reboot.md`, with read-only evidence tooling
  `deploy/collect-probe-reboot-evidence` / `deploy/probe-reboot-evidence.sh`; neither reboots a
  host, and the issue stays open until a real reboot and recorded evidence satisfy its criteria.
- **New-host cloud-init proof is missing:** both provisioning paths embed the same tuning script and
  unit tests assert the cloud-init content, but no new Vultr Probe/live VM was provisioned to prove
  the complete first-boot path end to end.
- **Release tooling follow-up (open issue #29):** `deploy/cut-release.sh` is not macOS-compatible
  (GNU-sed range expression; `sed: bad flag in substitute command: '}'`); v0.3.0 steps were
  replicated manually in Linux, and v0.3.1/v0.3.2 were cut in clean Linux containers. v0.4.0 and
  v0.5.0 were subsequently released from `main`; at `f9944f5` the script still contains the same
  non-portable expression. Fix or document Linux as required before the next release.
- Other limits: the issue #25 live validation used the host-state script at `2ef6626` against
  Probes still running v0.3.2 and installed no unreleased binary; v0.5.0's ICMP-only switch has
  repository tests and a recorded owner decision but no separate live-production verification in
  this repository. Chrony fleet-wide/`Leap status`/Agent-sandbox evidence and the
  `clock_error_ms=2.0` owner decision remain open; live Vultr firewall-group detach is stub-tested
  only; pinned STAMP interop is IPv4-loopback only; pre-existing `cargo fmt --all --check` debt
  remains.

### Historical evidence boundary

The sections below record runs on their named SHAs: `348abdb...` (final-tree verification),
`0a97009...` (independent review remediation), and `3789e3d...` (Opus gate remediation). They were
not rerun on `4cd33d4` / v0.3.0, `a1c9dac` / v0.3.1, `d5cd191` / v0.3.2, `0c2e072` / v0.4.0 or
`f9944f5` / v0.5.0. Statements in those sections such as "PR #27 open", "no merge/release" or
"canonical persisted tuning not yet applied" describe the state at the time of that historical run
only; use the current state above. The ADR-0009 issue #25 sections are current-main validation
evidence, not part of these SHA-bound STAMP runs.

---

# Historical evidence: Go-live verification ledger (STAMP branch)

Date: 2026-12-21 (local Colima/Linux verification environment)
Tested code SHA: `348abdbdf9e4ce5ae36e1dbe1aa05f3dbd15e582` (clean worktree; branch
`claude/stamp-go-live`). This ledger, ticket 31 and `.scratch/HANDOVER.md` are updated in a
documentation-only commit on top; no code changed after the tested SHA.

**Latest Opus-gate tested code SHA (2026-12-22):**
`3789e3d2e16ff7993f5df254d7d14116e406dad8` (clean worktree; docs-only commit on top).
See "Go-live Opus gate remediation (2026-12-22)" at the bottom.

Environment: Colima Ubuntu 24.04 aarch64 VM, 8 vCPU / 16 GiB, Docker image
`pingmesh-go-verify:local` (Rust 1.100.1, OpenSSH 9.2p1, nftables 1.0.6, iproute2 6.1.0,
Playwright 1.66.1 + Chromium, `stamp-suite 1.1.0` pinned at `/opt/stamp-suite/bin/stamp-suite`),
ClickHouse sidecar `pingmesh-go-clickhouse` (`24.8.14.39`), IPv6 enabled in the kernel. The
worktree was mounted read-only at `/src`; caches were the `pingmesh-go-*` volumes. Existing
`catflow-*` and `vultr-gis-*` services were not touched.

## Final-tree commands and results

All commands were bounded with explicit `timeout` deadlines and run sequentially without
competing cargo/Controller/smoke/clippy work. Logs remain under `/tmp/pingmesh-final-*.log`.

| Check | Command (inside the Linux container unless noted) | Result |
|---|---|---|
| Clippy | `cargo clippy --locked --workspace --all-targets -- -D warnings` | **clean** (exit 0); 5 pre-existing lints fixed in `66ecfd3` |
| Workspace libs | `cargo test --locked --workspace --lib` | **145 passed, 0 failed** (agent 44, controller 39, export 22, stamp 40, testkit 0) |
| Controller full suite | `cargo test --locked -p pingmesh-controller --no-fail-fast` with `PINGMESH_TEST_CLICKHOUSE_URL=http://pingmesh-go-clickhouse:8123` and `PINGMESH_REQUIRE_BROWSER=1` | **353 passed, 0 failed, 1 ignored** (`triage_day_cost` ignored); `browser.rs` ran and passed 1/1 (no silent skip) |
| Whole-system smoke | `cargo test --locked -p pingmesh --test smoke` with ClickHouse URL | **3 passed, 0 failed** in 294.29 s; includes STAMP IPv4/IPv6 Matrix, STAMP Pair JSON/histogram/absolute-delay withholding, STAMP HTML view and CSV-STAMP healthy assertions |
| Pinned STAMP interop | `stamp-suite --version` == `stamp-suite 1.1.0`; `STAMP_SUITE_BIN=/opt/stamp-suite/bin/stamp-suite cargo test --locked -p pingmesh-stamp --test interop -- --ignored --test-threads=1` | **4 passed, 0 failed** (our sender and upstream sender, stateless and stateful) |
| Deploy unit tests (host) | `python3 -m unittest discover -s deploy/tests` | **120 tests OK, skipped=1** (macOS has no `nft`) |
| Agent five consecutive full passes | `cargo test --locked -p pingmesh-agent` (default libtest parallelism, **no `--test-threads`**) × 5, fresh container per pass, same target/registry caches | **5/5 green**; 44 unit + 14 black_box + 3 firewall + 6 safety + 12 stamp + 4 trace + 0 doctests = **83 passed, 0 failed** each pass |

### Agent pass detail (all on `348abdbdf9e4ce5ae36e1dbe1aa05f3dbd15e582`)

| Pass | UTC start | Duration | VM loadavg start (1/5/15 min) | Container loadavg samples: median / max | Result |
|---|---|---|---|---|---|
| 1 | 2026-12-21 20:58:03Z | ~660 s | 0.71 / 0.91 / 0.86 | 0.34 / 0.98 | 83 passed, exit 0 |
| 2 | 2026-12-21 21:09:06Z | ~657 s | 0.51 / 0.44 / 0.60 | 0.64 / 1.72 | 83 passed, exit 0 |
| 3 | 2026-12-21 21:20:06Z | ~657 s | 0.39 / 0.59 / 0.68 | 0.29 / 1.10 | 83 passed, exit 0 |
| 4 | 2026-12-21 21:31:06Z | ~657 s | 0.17 / 0.29 / 0.48 | 0.32 / 1.08 | 83 passed, exit 0 |
| 5 | 2026-12-21 21:42:06Z | ~657 s | 0.18 / 0.35 / 0.42 | 0.21 / 1.15 | 83 passed, exit 0 |

Each pass recorded 46 `/proc/loadavg` samples at 15 s intervals in its log. The pass-2 median
(0.64 on 8 vCPU) is the highest; no competing local suites were running.

## Failures found and fixed during this verification

1. **Clippy was not clean on the reviewed tree** (`63212dd`): five pre-existing lints in
   `crates/controller/src/order.rs` (`unnecessary_map_or`), `store.rs`
   (`chunks_exact_to_as_chunks`), `lib.rs` (`manual_is_multiple_of`,
   `items_after_test_module`) and `timeline.rs` (`manual_is_multiple_of`). Fixed without
   behavior change in `66ecfd35673da91805ca49d2b8569b181ae18453`; full clippy then passed.
2. **Agent pass 1 on `66ecfd3` failed** `the_forward_and_reverse_delays_come_out_as_the_stand_in_reflector_sets_them_and_sum_to_the_round_trip`
   at `crates/agent/tests/stamp.rs:1234`: Forward 23.176–23.640 ms + Reverse 7.349–7.496 ms
   against RTT 31.192–31.816 ms. Diagnosed as a test-side statistical error: medians are not
   linear across three independently bucketed histograms, so sum-of-medians need not lie in
   the median-of-sum bucket. Fixed test-first in
   `348abdbdf9e4ce5ae36e1dbe1aa05f3dbd15e582` by replacing only the sum assertion with exact
   bucket-edge bounds on histogram **means** (linear, so mean Forward + mean Reverse equals
   mean corrected RTT per Ping), keeping the individual median bounds and all behavior
   assertions unchanged. Targeted rerun passed in 80.37 s; the five consecutive full passes
   above then all passed on the fixed SHA.

## Residual limitations and owner decisions

- **No merge, release, tag, deployment, push, or GitHub Actions** was performed. `Cargo.toml`
  is still `0.2.0` while `v0.2.0` exists on `main`; per `docs/agents/versioning.md`, merging
  this branch to `main` must cut a new version (e.g. `0.3.0`) with `deploy/cut-release.sh`.
- **Pre-existing `cargo fmt --all --check` debt remains** in `crates/agent/src/run.rs`,
  `crates/agent/src/tcp.rs`, `crates/controller/src/lib.rs`,
  `crates/controller/tests/support/mod.rs`, `crates/controller/tests/triage_narrowing.rs`,
  `crates/agent/tests/black_box.rs` and `crates/agent/tests/firewall.rs`; the owner deferred
  a formatting-only commit until feature branches merge. Changed lines in this pass were kept
  formatted and clippy-clean.
- **Evidence is local aarch64 Linux containers**, not the x86_64 static release build or
  GitHub CI. `crates/stamp/tests/interop.rs` remains IPv4-loopback only (no IPv6/PTP interop).
- **Owner decisions still open** (recorded, not invented): whether to merge
  `claude/triage-24h-memory` and cut the next version; whether the STAMP reply TTL becomes a
  GitHub issue; peer-only STAMP reflection when the host firewall is `none`; Vultr Firewall
  Group capacity at ~10 dual-stack Probes; acceptance of ticket 30's configurable clock error
  thresholds/design choices and ticket 26/29 evidence substitutions; plus the remaining
  ticket 31 owner sign-off for the documented veth outlier policy.
- Test containers, the ClickHouse sidecar, the `pingmesh-go-net` network, `pingmesh-go-*`
  volumes/image and per-test namespaces used for this ledger were cleaned up after the runs;
  `/tmp` logs were kept as evidence.

## Independent review remediation (2026-12-21)

Reviewed tree was `dbafdb25076dfc6a6f6f47570043ffaeb3bd2bd2`; code and tests were
fixed in `0a970091e598566316ea93fcd54d781a7c606141` (this ledger and ticket notes
are a docs-only commit on top; no production hosts were touched). Environment:
the existing `pingmesh-rv-verify:local` Linux container, ClickHouse sidecar
`pingmesh-rv-clickhouse` (`24.8.14.39`), read-only source at `/src`, caches
`pingmesh-rv-target` and `pingmesh-rv-registry`.

### Findings actioned in `0a97009`

- **Reflection review:** shared production `Attributor`/`ReflectedCount`/`Settled`
  in `pingmesh_export` (testkit stale copy deleted); Controller validates
  `answered <= sent` and completes structural validation before dropping an
  untrusted `reflected` count (no partial mutation/log on refused exports).
  In-range duplicate/restart/eviction and in-bounds stale counts from pre-fix
  Agent buffers are recorded as accepted count-only limitations (ticket 27).
- **Rollout review:** added executable probe-first rollback
  `deploy/upgrade-cluster.sh --rollback` + Controller
  `upgrade-agents --binary PATH --rollback` + `AgentTransport::clear_agent_windows`;
  Agent state handling stops the service and removes only `windows/*.json`,
  keeping `config.json` and `last-export`; README/script header corrected
  (`agent export` is not a drain; Controllers roll back second). Firewall
  duplicate group names now fail safely instead of guessing; CSV-mode and
  rename detach limits documented.
- **Tuning review:** `deploy/probe-tuning.sh` now also writes
  `/etc/modules-load.d/nf_conntrack.conf` (`nf_conntrack`) so `systemd-sysctl`
  can apply `net.netfilter.*` at boot; `--check` verifies the persisted files as
  well as runtime values; `deploy/install-probe-tuning` now bounds SSH liveness
  and remote execution (`ServerAliveInterval`, `timeout 180`).

### Commands and results on `0a97009` (working tree clean before commit)

| Check | Command | Result |
|---|---|---|
| Workspace libs | `cargo test --locked --workspace --lib` | **171 passed, 0 failed** (agent 66, controller 43, export 22, stamp 40) |
| Controller targeted suites | `cargo test --locked -p pingmesh-controller --test firewall --test stamp --test upgrade --test inventory --test ssh_transport` with `PINGMESH_TEST_CLICKHOUSE_URL=http://pingmesh-rv-clickhouse:8123` | **64 passed, 0 failed** (firewall 18, inventory 9, ssh_transport 11, stamp 18, upgrade 8) |
| Agent black-box attribution | privileged container, `cargo test --locked -p pingmesh-agent --test stamp a_lost_ping_that_cannot_be_attributed` | **1 passed, 0 failed** |
| Clippy | `cargo clippy --locked --workspace --all-targets -- -D warnings` | **clean** |
| Deploy unit tests | `python3 -m unittest discover -s deploy/tests -q` | **141 tests OK, 1 skipped** (macOS no `nft`) |
| Syntax / whitespace | `bash -n deploy/upgrade-cluster.sh deploy/install-probe-tuning deploy/update`, `sh -n deploy/probe-tuning.sh`, `git diff --check` | clean |

### Remaining live-fleet / live-evidence items (not changed here)

- **Probe tuning live fleet:** the 33 Probes were tuned on 2026-12-21 with the
  ad-hoc `/tmp/pingmesh-fleet-tuning/apply.py`, not the reviewed
  `deploy/probe-tuning.sh`. Runtime values matched, but persisted files differ
  (no `nf_conntrack_buckets` sysctl line/header, different modprobe comment, no
  `/etc/modules-load.d/nf_conntrack.conf`). The new `--check` now detects that
  persisted drift, and re-running `deploy/install-probe-tuning pingmesh-deploy`
  will write the canonical files and the modules-load entry. No host was
  rebooted, so post-reboot persistence (including sysctl ordering) still needs a
  live verification stage; this task did not mutate production.
- **Chrony:** fleet-wide chrony installation/Leap status, the raw host log, and
  `chronyc tracking` under the shipped Agent unit sandbox remain unverified
  (ticket 09); the `clock_error_ms = 2.0` assumption remains an owner decision.
- **Vultr Firewall Group detach API:** `PATCH /instances/{id}
  {"firewall_group_id": ""}` has only been exercised against the stub/fake API;
  CSV-inventory detach and out-of-band group rename remain manual operator
  steps documented in README.
- No old v0.2.0 binary was executed; rollback compatibility remains source-level
  plus stub/CLI tests. No full Controller suite/browser, whole-system smoke,
  five-pass Agent sweep, or pinned stamp-suite interop was rerun in this
  remediation round.

## Go-live Opus gate remediation (2026-12-22)

Tested code SHA: `3789e3d2e16ff7993f5df254d7d14116e406dad8` on branch
`claude/stamp-go-live` (this ledger, HANDOVER and ticket notes are a docs-only commit on top;
no code changed after the tested SHA). `git status --porcelain` was clean (0 lines) before
and after verification. Environment: privileged Linux container from
`pingmesh-rv-verify:local`, ClickHouse sidecar `pingmesh-rv-clickhouse` (`24.8.14.39`),
source mounted read-only at `/src`, caches `pingmesh-rv-target` and `pingmesh-rv-registry`.
All long commands were bounded with `timeout`; logs remain under `/tmp/pingmesh-pr27-final/`.

### Blocking failure found and fixed

System verification and the first five-pass attempt on `ca3e9aa` failed
`dropping_the_peers_stamp_answers_shows_the_same_loss_as_reverse`
(`crates/agent/tests/stamp.rs:1032`) with `sent: 60, answered: 60, reflected: Some(60)`
and no lost Pings (observed 8/8 failures on that tree).

Root cause: `send_datagram` retried a reply without its `IP_PKTINFO` source-address option
on `EPERM`, assuming the kernel had refused the option. An nftables `drop` in the output
chain also returns `EPERM` from `sendmsg`; the retry consumed another `numgen inc` count
and was usually delivered, silently erasing the reply-loss impairment.

Fix in `3789e3d` (`crates/agent/src/stamp.rs`): extracted `refused_source_option`, restricted
the no-option fallback to `EINVAL`, `EADDRNOTAVAIL` and `ENOPROTOOPT`, and left `EPERM`
as a send error (the reply loop already ignores it) so a dropped packet is not retried.
Added unit test `an_output_drop_is_not_retried_as_a_refused_source_option`.

TDD evidence:
- On `ca3e9aa`, the targeted reply-drop test failed red with the same
  `sent=60, answered=60, reflected=Some(60)` after 96.60 s (`stamp-red.log`).
- With the helper still including `EPERM`, its unit test failed at the new assertion
  (`unit-red.log`); after removing `EPERM` the unit test passed (`unit-green.log`).
- The targeted integration test then passed in 107.88 s (`stamp-green.log`).

### Commands and results on `3789e3d` (clean worktree)

| Check | Command (in the Linux container unless noted) | Result |
|---|---|---|
| Workspace libs | `cargo test --locked --workspace --lib` | **172 passed, 0 failed** (agent 67, controller 43, export 22, stamp 40) |
| Controller full suite | `cargo test --locked -p pingmesh-controller --no-fail-fast` with `PINGMESH_TEST_CLICKHOUSE_URL=http://pingmesh-rv-clickhouse:8123` and `PINGMESH_REQUIRE_BROWSER=1` | **366 passed, 0 failed, 1 ignored** (`triage_day_cost`); `browser.rs` ran and passed 1/1 |
| Whole-system smoke | `cargo test --locked -p pingmesh --test smoke` with ClickHouse | **3 passed, 0 failed** in 226.95 s; includes real-SSH upgrade/restart assertions |
| Clippy | `cargo clippy --locked --workspace --all-targets -- -D warnings` | **clean, exit 0** |
| Pinned STAMP interop | `env STAMP_SUITE_BIN=/opt/stamp-suite/bin/stamp-suite cargo test --locked -p pingmesh-stamp --test interop -- --ignored --test-threads=1` | **4 passed, 0 failed** |
| Deploy unit tests (host macOS) | `python3 -m unittest discover -s deploy/tests` | **141 tests OK, 1 skipped** (`nft` unavailable on macOS) |
| Deploy unit tests (Linux container) | same command with read-only `/src` and the worktree `.git` directory mounted read-only at its host path | **141 tests OK, 0 skipped** (the earlier 1 failure was only the unmounted worktree `.git` pointer, not a repo failure) |
| Formatting diagnostic | `cargo fmt --all --check` | **exit 1** on pre-existing repo-wide debt; this fix's added lines are rustfmt-clean and no reformatting was performed |

Agent five consecutive full passes, fresh privileged container per pass, default libtest
parallelism (no `--test-threads`):

| Pass | UTC start | Duration | Result |
|---|---|---|---|
| 1 | 2026-12-22 00:42:43Z | 681 s | **106 passed, 0 failed** (67 unit + 14 black_box + 3 firewall + 6 safety + 12 stamp + 4 trace), rc 0 |
| 2 | 2026-12-22 00:54:07Z | 657 s | **106 passed, 0 failed**, rc 0 |
| 3 | 2026-12-22 01:05:06Z | 658 s | **106 passed, 0 failed**, rc 0 |
| 4 | 2026-12-22 01:16:05Z | 659 s | **106 passed, 0 failed**, rc 0 |
| 5 | 2026-12-22 01:27:05Z | 659 s | **106 passed, 0 failed**, rc 0 |

VM load before/after each pass stayed between 0.20 and 1.77 on the 8-vCPU VM; the detailed
meta files are `agent-pass-1..5.meta` under `/tmp/pingmesh-pr27-final/`.

### Live-fleet tuning outcome (read-only verification, 33/33 Probes)

- **Runtime values: 33/33 OK.** All approved conntrack/timeout/TCP/backlog/port sysctl
  values matched, runtime `hashsize=32768`, current `nf_conntrack_count` 974 (`nrt`) to
  2336 (`dfw`) against `nf_conntrack_max=65536`, zero new `nf_conntrack: table full` dmesg
  messages, and no NIC or qdisc drop increase. The 8 hosts listed in `hosts_failed` only
  had +1–3 pre-existing background `TcpExtLockDroppedIcmps` counter events, not attributed
  to the tuning.
- **Canonical persisted state NOT yet applied.** The live Probes were tuned with the ad-hoc
  `/tmp/pingmesh-fleet-tuning/apply.py`. On-host persisted hashes are:
  `/etc/sysctl.d/99-pingmesh-tuning.conf`
  `04c17cff4355930233d97f4dce0478daa1ba2d77825533d60eb4d7b1ec279e9a` (33/33) and
  `/etc/modprobe.d/nf_conntrack.conf`
  `cef12d89f08134a73e546760e0957c5e4315f6c3a634b966a7ed8b303ba0512f` (33/33), with no
  `/etc/modules-load.d/nf_conntrack.conf` written. Canonical `deploy/probe-tuning.sh`
  expects `c463f9c0e515904834a375bfbfabf74d139d64c86622b59d8a1caa5a3e89bb97`,
  `677978f98f05770d0ef5576ac109d438a8a44bf175e714bf4b1695d13d2bc8a4` and
  `dd1a52e6a8cffaffd67a3e0948d5bdda84172d7610aadf1767ccd2393ebb8ead`. Therefore the new
  `deploy/probe-tuning.sh --check` persisted-file verification would fail 33/33 until the
  approved live-fleet tuning agent re-runs `deploy/install-probe-tuning pingmesh-deploy`.
  No host was rebooted or re-tuned by this PR/verification task; post-reboot persistence
  remains to be verified live.
- No MTR runs, diagnostic storms, firewall changes or other production mutations were done.

### Remaining limitations

- **Probe persisted tuning drift / boot persistence** as above; highest live observed
  conntrack count is far below max and no new table-full messages were seen, but canonical
  files and `modules-load.d` still need the live-fleet tuning pass and reboot check.
- **Chrony:** fleet-wide chrony/`Leap status`, raw host transcript, `chronyc` under the
  shipped Agent unit sandbox, and the 2 ms combined error-bound owner decision remain
  unverified/recorded in ticket 09.
- **Vultr:** live `PATCH /instances/{id} {"firewall_group_id": ""}` not exercised; CSV-mode
  and out-of-band group rename remain documented manual steps.
- **Rollback:** no old v0.2.0 binary executed; verified by stub/CLI/shell tests and source
  inspection only.
- **Formatting:** pre-existing repo-wide `cargo fmt --all --check` debt remains; no
  formatting-only commit was added.
- Evidence is local aarch64 Linux containers, not the x86_64 static release build or GitHub
  CI; pinned interop is IPv4-loopback only.
- No merge to `main`, release, tag, binary deployment, force-push or GitHub Actions run was
  performed.
