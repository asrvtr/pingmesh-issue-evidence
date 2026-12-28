# Where this stands, 22 December 2026 (evening)

Operational handover for the next operator. **This page is current operational state; the
historical test evidence is in `.scratch/pingmesh/go-live-verification.md` and is tied to the code
SHA recorded in each historical section.** Do not read an older run as a test of a later commit,
release, or the deployed binary.

## Current main and releases

| ref | commit | state |
|---|---|---|
| `main` / `origin/main` | `f9944f5` (`Release v0.5.0`, tag `v0.5.0`) | current; released, production rollout not recorded here |
| `v0.4.0` | `0c2e072` (merge `1543947` of issue #25 work) | released; superseded |
| `v0.3.2` | `d5cd191` (PR #33 merge `1632795`) | released; last recorded production deployment; superseded |
| `v0.3.1` | `a1c9dac` (merge `960bc45` of `b52fe88`) | released and previously deployed; superseded |
| `v0.3.0` | `4cd33d4` (PR #27 merge `4a93e90`) | released and previously deployed; superseded |

- **PR #27 is merged, not open.** Merge commit
  `4a93e90fce09cf061ccd5e6f680b68a687ac134e` on 2026-12-22T01:48:42Z, parents `bdcbf33` +
  `2649ad3`. Its tested code SHA was `3789e3d2e16ff7993f5df254d7d14116e406dad8`; `2649ad3` added
  documentation only, and the merge tree matches the PR head. Historical test evidence for that
  tree is in `.scratch/pingmesh/go-live-verification.md` (not rerun on later code).
- **Release v0.3.0:** commit `4cd33d4e4a928b77d08b534dd604fe523d184ac3`, tag `v0.3.0`, published
  2026-12-22T01:55:11Z. `deploy/cut-release.sh 0.3.0 --push` failed on macOS BSD sed, so the exact
  release steps were replicated in a clean Linux environment; see release tooling below.
- **Release v0.3.1:** merge `960bc459453d26537f9d99ce748071983f9cc603` (`b52fe88`, non-blocking
  `chronyc tracking`), release commit `a1c9dac96b96930ba5ae1687d851f09b1c83d089`, tag `v0.3.1`.
- **Release v0.3.2:** PR #33 merged `1632795c8734a522a92005ff6c3477ba7ad29dcd` (issue #32 closed;
  implementation `7cd2399`), release commit `d5cd19116512d2a77d6af06be8e3f58168f4880a`, tag
  `v0.3.2`. It adds fixed-TTL `dest_probe` destination-loss accounting and per-Probe trace
  serialization.
- **Release v0.4.0:** merge `15439476ac5b1c6fa235fabaa5adfffa3f406d0e` of issue #25 host-state
  trace validation (reviewed code `2ef66260ab7bff387de9dcbef5ceedaf9925e1d8`), release commit
  `0c2e07297a93d5dfd52c4f7a32e90799abde52ee`, tag `v0.4.0`, tagged 2026-12-22T21:22:09Z (GitHub
  Release published 21:27:50Z). It adds the bounded `traces.host_state` snapshot and the Agent's
  `firewall-applied` marker. The live validation of the host-state script at `2ef6626`, the idle
  Probe control, snapshot size/retention estimates and x86_64 build record are in
  `docs/adr/0009-packet-loss-investigation-record.md`; that validation installed no unreleased
  binary.
- **Release v0.5.0 (current main):** merge `5e9bdb61c0e4f5a94aed122f7ef645df88f55839` of
  `26593313ef0b39d3e5610647a1742bdea507d1a2`, release commit
  `f9944f53adc89a8885eb31ece8ad36b6540da3a0`, tag `v0.5.0`, tagged 2026-12-22T21:54:38Z (GitHub
  Release published 22:00:46Z). New automatic, manual and vendor-diagnostic mtr traces are
  ICMP-only; historical TCP rows remain readable. The protocol decision is in
  `docs/adr/0010-traces-are-mtr-run-by-the-primary.md` and ADR-0009's "Protocol decision after the
  control".

## Production deployment state

Last recorded production verification **2026-12-22T15:50Z**, before v0.4.0 and v0.5.0 were
released:

- At that check both Controllers (`ewr`, `fra`) and **all 33/33 Probes** ran `pingmesh 0.3.2
  (export format 2)`; APIs were healthy with no startup/schema errors.
- v0.3.2 was rolled out Controllers-first and then Probes with
  `deploy/upgrade-cluster.sh /Users/asr/src/pingmesh/pingmesh-deploy --binary ...` (published
  binary SHA-256 `23ff036877e9839548223822d5fe9413c53fbe5d77e7ed96c426215c99760241`).
- The live `ord <-> ewr` IPv4 acceptance trace (TCP and ICMP, both directions) stored `dest_probe`
  records (`mtr_version=0.95`, requested 10, answered 10, no error) and rendered
  "No loss to the destination: 10 of 10 probes answered within 900 ms." Intermediate per-TTL loss
  stayed only as path diagnostics.
- v0.3.0 was verified on both Controllers and 33/33 Probes on 2026-12-22T02:18Z; v0.3.1 was
  verified the same way at 03:51Z. v0.3.2 supersedes both.
- **Current `main` is v0.5.0.** Repository evidence records no production rollout or post-rollout
  verification of v0.4.0 or v0.5.0; do not read the 15:50Z report as evidence for them. **Remaining
  binary rollout:** v0.4.0 and v0.5.0 (and any later release) need the normal Controllers-first
  then Probes rollout. After rollout, confirm the deployment-bound check from ADR-0009: a newly
  stored production trace contains `host_state` and the upgraded Agent writes `firewall-applied`.
  No old `v0.2.0` binary was executed; rollback compatibility remains verified only by source,
  stub/CLI and shell tests.

## Canonical Probe kernel tuning: 33/33 validated

Applied and verified on **2026-12-22 at 01:44:07-01:58:23Z** from the clean
`/Users/asr/src/pingmesh-stamp-go-live` checkout at `2649ad38285a4994990aca4f4c17345d7b190711`
(whose tree matches merged main `4a93e90`). Inventory: 33 Probes, `inventory.csv` SHA-256
`8a55f242769dd0edef50b4d77b02851ea8a12a758424acd821d66fbe720555fd`. The installed script hashes
match current `main` (no tuning script changes landed through v0.5.0):
`deploy/install-probe-tuning` `f2e0d90d...`, `deploy/probe-tuning.sh` `1dcde702...`,
`deploy/diagnose-pair` `41a003f0...`.

Commands run (all bounded):
```sh
timeout 700 deploy/install-probe-tuning /Users/asr/src/pingmesh/pingmesh-deploy --metro jnb --jobs 1
timeout 700 deploy/install-probe-tuning /Users/asr/src/pingmesh/pingmesh-deploy --metro jnb --jobs 1 --check
timeout 3600 deploy/install-probe-tuning /Users/asr/src/pingmesh/pingmesh-deploy --jobs 1
timeout 3600 deploy/install-probe-tuning /Users/asr/src/pingmesh/pingmesh-deploy --jobs 1 --check
python3 /tmp/pingmesh-canonical-fleet-tuning/recheck.py   # independent bounded SSH recheck
timeout 3600 deploy/install-probe-tuning /Users/asr/src/pingmesh/pingmesh-deploy --jobs 1 --check  # independent final read-only check
```

Results: **33/33 Probes OK, 0 failures**; the final independent `--check` exited 0. All 17 runtime
sysctls matched, runtime `hashsize=32768`, and the persisted files were byte-exact on every Probe:

```text
c463f9c0e515904834a375bfbfabf74d139d64c86622b59d8a1caa5a3e89bb97  /etc/sysctl.d/99-pingmesh-tuning.conf
677978f98f05770d0ef5576ac109d438a8a44bf175e714bf4b1695d13d2bc8a4  /etc/modprobe.d/nf_conntrack.conf
dd1a52e6a8cffaffd67a3e0948d5bdda84172d7610aadf1767ccd2393ebb8ead  /etc/modules-load.d/nf_conntrack.conf
```

`nf_conntrack_count` was 961-2576 of 65536; no new `nf_conntrack: table full` dmesg messages
(pre-existing totals on `itm` 13, `fra` 12, `sea` 7 unchanged; 0 elsewhere); no NIC drop/error
increases and zero qdisc drop/overlimit deltas. Informational only: `TcpExtLockDroppedIcmps`
background increments totalling +26 on 11 hosts. **No Probe was rebooted.**

**Exact historical log locations (2026-12-22 run):**

- `/tmp/pingmesh-canonical-fleet-tuning/01-apply-jnb.log`
- `/tmp/pingmesh-canonical-fleet-tuning/02-check-jnb.log`
- `/tmp/pingmesh-canonical-fleet-tuning/03-apply-fleet.log`
- `/tmp/pingmesh-canonical-fleet-tuning/04-check-fleet.log`
- `/tmp/pingmesh-canonical-fleet-tuning/05-recheck.log`
- `/tmp/pingmesh-canonical-fleet-tuning/recheck.py`
- `/tmp/pingmesh-canonical-fleet-tuning/recheck-summary.md`, `.tsv`, `.json`
- `/tmp/pingmesh-canonical-fleet-tuning/recheck/<metro>.txt` (33 per-host logs)
- `/tmp/pingmesh-canonical-fleet-tuning/00-sha.txt`, `00-inventory-sha256.txt`
- Release/run evidence from the same directory: `12-gh-runs-1.json`, `12-release-run.json`,
  `13-release-assets.json`
- Pre-canonical baseline (ad-hoc tuning on 2026-12-21T23:54-23:55Z, historical only):
  `/tmp/pingmesh-fleet-tuning/verification/*.txt` and
  `/tmp/pingmesh-fleet-tuning/verification-summary.{json,md,tsv}`.

These are `/tmp` evidence paths, not repository files. The workstation rebooted after the run and
the directories are no longer present in the current workspace; they are recorded here from the
verification reports. A read-only `deploy/install-probe-tuning pingmesh-deploy --jobs 1 --check`
re-verifies the persisted files and runtime values without changing a host.

## Remaining live work and limitations

- **Live reboot persistence (open issue #28):** not yet proven on a real Probe reboot. Persisted
  files, `/etc/modules-load.d/nf_conntrack.conf`, `/etc/modprobe.d/nf_conntrack.conf` and
  `systemd-sysctl` ordering are present/correct by inspection and unit stubs, and runtime
  `hashsize=32768` was verified, but no Probe was rebooted. The approved-window canary runbook is
  `docs/runbooks/probe-tuning-reboot.md`; `deploy/collect-probe-reboot-evidence` is its read-only
  pre/post-boot/post-refill evidence tool (never reboots). A real canary reboot and recorded
  evidence are still required; issue #28 remains open (`Refs #28`).
- **New-host cloud-init proof:** both provisioning paths embed the same `deploy/probe-tuning.sh`
  (`crates/controller/src/fleet.rs` via `include_str!` and `deploy/pingmesh-vultr`), and tests
  assert the cloud-init content (`deploy/tests/test_probe_tuning.py`,
  `deploy/tests/test_pingmesh_vultr.py`,
  `crates/controller/src/fleet.rs::tests::cloud_init_installs_and_runs_the_shared_probe_tuning_script`).
  No new Vultr Probe (or other live VM) has been provisioned since this work to prove the complete
  cloud-init -> first boot -> reboot path end to end; README still notes cloud-init/systemd units
  are not live-VM tested.
- **Release tooling (open issue #29):** `deploy/cut-release.sh` fails on macOS BSD sed at the
  workspace-version substitution (`sed: bad flag in substitute command: '}'`). v0.3.0's exact steps
  were replicated manually in a clean Linux environment (172 library tests passed); v0.3.1 and
  v0.3.2 were cut in clean Linux containers with the script. v0.4.0 and v0.5.0 were subsequently
  released from `main`; the script on `f9944f5` still contains the same non-portable GNU-sed
  expression. Fix the script's GNU-sed portability or document Linux as required before the next
  release.
- **Other evidence limits:** the issue #25 live validation in ADR-0009 used the host-state script
  at `2ef6626` against Probes still running v0.3.2 and installed no unreleased binary; v0.5.0's
  ICMP-only trace switch has repository tests and a recorded owner decision but no separate
  live-production rollout verification in this repository. Chrony fleet-wide `Leap status`/raw
  transcripts and `chronyc` under the shipped Agent unit sandbox are not fully verified, and the
  `clock_error_ms = 2.0` combined bound remains an owner decision; the live Vultr
  `PATCH /instances/{id}` firewall-group detach was only stub-tested with documented manual
  CSV/rename cases; pinned STAMP interop is IPv4-loopback only and live-VM IPv6 deployment is
  unproven.
- **Repository hygiene:** pre-existing `cargo fmt --all --check` debt remains on `f9944f5` (seen in
  `crates/agent/src/run.rs`, `crates/agent/src/stamp.rs` and other pre-existing files). No
  formatting-only commit has been made. The historical formatting list in older notes predates the
  STAMP merge; treat `cargo fmt --all --check` as the current diagnostic.

## Open GitHub issues (checked 2026-12-22)

- **#22** button to silence a Metro for 24 hours in the web UI.
- **#23** Metros are not sorted alphabetically within a continent in the Matrix.
- **#25** archived mtr output shows loss at hops where real loss may not exist (still open;
  host-state capture and the live control landed in v0.4.0, with the post-rollout `host_state` /
  `firewall-applied` check outstanding).
- **#26** version banner (running version and hash at the bottom of the screen).
- **#28** verify Probe kernel tuning survives a real reboot.
- **#29** `cut-release.sh` fails on macOS sed.
- **#30** refresh operational handover (this update).
- **#31** optimise Controller ClickHouse workload and server tuning.
- **#34** STAMP loss charts imply bidirectional loss when only one physical direction is lossy.
- **#35** compact viewport-sized tabbed Pair drill-down UI.
- **#36** architecture: agent-pulled signed configuration instead of SSH push.
- **#37** run the Probe Agent and routine Controller SSH as non-root `pingmesh`.

## Environment notes that still bite

- `gh pr merge` uses GraphQL, which this environment blocks. If a PR ever needs merging here, use
  the REST endpoint: `gh api -X PUT repos/asrvtr/pingmesh/pulls/N/merge -f merge_method=merge -f sha=...`.
- A PR cannot be self-approved (`gh api user` is the owner's own account); GitHub refuses with
  `422`.
- `deploy/upgrade-cluster.sh` is the rollout path; do not run `cut-release.sh` on macOS until #29 is
  fixed. `pingmesh agent export` is not a drain; rollback order still matters across the v1/v2
  export-format boundary (Probes first, then Controllers).
