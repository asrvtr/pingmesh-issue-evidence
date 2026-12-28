# Probe kernel tuning canary reboot verification (issue #28)

**Status:** this runbook and its read-only evidence tooling were prepared without
touching production. **No canary reboot has been performed**; no Probe has been
rebooted; issue #28 remains open (`Refs #28`). The tooling never reboots
anything and a completed local test run does not satisfy the issue. Close issue
#28 only after an approved maintenance window has produced and recorded the real
evidence below.

Issue #28's acceptance criteria are met only when one canary Probe is rebooted
in an approved window and the post-reboot evidence shows all of:

1. all 17 sysctls match, runtime `nf_conntrack` `hashsize` is `32768`, and the
   three canonical persisted files are present and byte-exact;
2. `nf_conntrack` is loaded and no `nf_conntrack: table full` message appears
   since the reboot;
3. after the Mesh refills, conntrack occupancy has headroom and the table-full,
   softnet, NIC drop/error and qdisc drop/overlimit counters did not increase.

## Inputs

Run these commands from the repository checkout with the tooling:

```sh
DEPLOY=/Users/asr/src/pingmesh/pingmesh-deploy
CANARY=jnb          # one Probe only; choose a low-impact Metro for the window
VIA=ewr             # any installed Controller that can SSH to the Probe
EVIDENCE=/tmp/pingmesh-probe28-$CANARY
mkdir -p "$EVIDENCE"
date -u +%Y-%m-%dT%H:%M:%SZ | tee "$EVIDENCE/00-started-at.txt"
git rev-parse HEAD | tee "$EVIDENCE/00-tooling-sha.txt"
```

Both tools below are read-only. `deploy/collect-probe-reboot-evidence` runs
`deploy/probe-tuning.sh --check` and `deploy/probe-reboot-evidence.sh` over the
Controller-to-Probe SSH path; it refuses a Metro missing from the Inventory and
takes exactly one `--metro`. Run the shell blocks in this runbook in `bash`
(the wait loop uses `date +%s` for its deadline and assumes `ssh`, `timeout`,
`curl` and `python3` are available).

## Step 1 — Preflight in the approved window

Confirm the canary is healthy and its canonical tuning check already passes
before rebooting it:

```sh
timeout 300 deploy/install-probe-tuning "$DEPLOY" --metro "$CANARY" --jobs 1 --check
```

If this fails, fix the persisted drift with the normal approved tuning rollout
(`deploy/install-probe-tuning "$DEPLOY" --metro "$CANARY" --jobs 1`) and repeat
the preflight. Do not reboot a Probe whose canonical check is failing.

## Step 2 — Record the pre-reboot baseline

```sh
timeout 630 deploy/collect-probe-reboot-evidence "$DEPLOY" \
  --metro "$CANARY" --via "$VIA" --phase pre --output "$EVIDENCE/pre.json"
```

Exit status `0` and `ok   $CANARY pre` mean the canonical check passed, all
required evidence was collectable (no missing/`na` values), conntrack occupancy
was within the headroom limit, and the baseline was recorded. By default the
pre phase fails when `conntrack_count` exceeds 50% of `nf_conntrack_max`; if the
canary legitimately runs hotter before the reboot, pass a reviewed
`--max-conntrack-pct N` (1-100, default 50) to raise that bound. Save the
report: it contains the old `boot_id`, runtime sysctls, hashsize, file SHA-256s,
conntrack count/max, Agent last-export and the counter baselines.

## Step 3 — Reboot the canary (approved window only)

Reboot only the one canary Probe, from a Controller SSH path. `--no-block`
returns before the connection drops:

```sh
CTL=$(cat "$DEPLOY/controllers/$VIA/address")
PROBE=$(awk -F, -v m="$CANARY" 'NR>1 && $1==m {print $2}' "$DEPLOY/inventory.csv")
timeout 30 ssh -o BatchMode=yes -o ConnectTimeout=15 "root@$CTL" \
  "ssh -i /etc/pingmesh/id_ed25519 -o BatchMode=yes -o ConnectTimeout=10 \
   -o StrictHostKeyChecking=accept-new root@$PROBE 'systemctl reboot --no-block'"
```

Do not reboot any other Probe, Controller, or the fleet. If this command fails,
stop and inspect; do not assume the Probe rebooted.

## Step 4 — Wait for the new boot (bounded)

This loop has a 25-second per-SSH timeout and a 10-minute overall deadline. It
accepts only a different `boot_id` than the pre-reboot report:

```sh
OLD_BOOT=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["evidence"]["boot_id"])' "$EVIDENCE/pre.json")
CTL_SSH="ssh -o BatchMode=yes -o ConnectTimeout=15 -o ServerAliveInterval=15 -o ServerAliveCountMax=2"
PROBE_SSH="ssh -i /etc/pingmesh/id_ed25519 -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=2 -o StrictHostKeyChecking=accept-new"
deadline=$(( $(date +%s) + 600 ))
while :; do
  timeout 25 $CTL_SSH "root@$CTL" \
    "$PROBE_SSH root@$PROBE cat /proc/sys/kernel/random/boot_id" \
    2>/dev/null > "$EVIDENCE/current-boot-id" || true
  NOW_BOOT=$(tr -d '[:space:]' < "$EVIDENCE/current-boot-id")
  if [ -n "$NOW_BOOT" ] && [ "$NOW_BOOT" != "$OLD_BOOT" ]; then
    echo "new boot_id: $NOW_BOOT"
    break
  fi
  if [ "$(date +%s)" -ge "$deadline" ]; then
    echo "timed out waiting for $CANARY's new boot_id after reboot" >&2
    exit 1
  fi
  sleep 10
done
```

The old boot id was `$OLD_BOOT`. If the Probe is unreachable or still reports
the old boot id, stop and investigate; never proceed on an unconfirmed reboot.

## Step 5 — Immediate post-boot verification

```sh
timeout 630 deploy/collect-probe-reboot-evidence "$DEPLOY" \
  --metro "$CANARY" --via "$VIA" --phase post-boot \
  --baseline "$EVIDENCE/pre.json" --output "$EVIDENCE/post-boot.json"
```

The baseline must be a `pre` report for the same `--metro`; the tool refuses a
baseline whose `metro` or `phase` does not match. This fails unless `boot_id`
changed, `probe-tuning.sh --check` passes all 17 runtime sysctls + runtime
`hashsize=32768` + the three canonical persisted files,
`nf_conntrack` is loaded, no `nf_conntrack: table full` line is in the current
boot's `dmesg`, all required evidence was collectable, and conntrack occupancy
is at most 50% of `nf_conntrack_max`. The report also records the three file
SHA-256s and every runtime sysctl value.

## Step 6 — Wait for the Mesh to refill, then verify counters

Wait at least 15 minutes after the post-boot check (one bounded command, no
unbounded polling):

```sh
timeout 960 sleep 900
```

On an admin address that can reach the Primary Controller's `bind` URL from
`/etc/pingmesh/controller.toml`, confirm the canary is being pulled and has
fresh Windows (expect recent `last_pull` and `cursor_lag_secs` under 240):

```sh
PRIMARY_HTTP=http://10.0.0.5:8080   # set to the Primary's bind address
timeout 60 curl -fsS "$PRIMARY_HTTP/api/probes" | \
  CANARY="$CANARY" python3 -c '
import json, os, sys
for p in json.load(sys.stdin)["probes"]:
    if p["metro"] == os.environ["CANARY"]:
        print(p["metro"], "last_pull=", p["last_pull"], "cursor_lag_secs=", p["cursor_lag_secs"])
'
```

Then record the post-refill evidence with the post-boot report as baseline:

```sh
timeout 630 deploy/collect-probe-reboot-evidence "$DEPLOY" \
  --metro "$CANARY" --via "$VIA" --phase post-refill \
  --baseline "$EVIDENCE/post-boot.json" --output "$EVIDENCE/post-refill.json"
```

The baseline must be a `post-boot` report for the same `--metro`; a mismatched
`metro` or `phase` is refused. This fails unless the `boot_id` is still the
same reboot, the Agent service is active, its `last-export` advanced since
post-boot (so it is exporting after the Mesh refill), every
table-full/softnet/NIC/qdisc counter stayed equal to the
post-boot value (zero increases), conntrack count is above zero and at most 50%
of `nf_conntrack_max`, and the canonical check still passes.

## Step 7 — Record the evidence in issue #28

Attach or paste `pre.json`, `post-boot.json` and `post-refill.json` (or their
hashes and the report paths), plus this summary, in a comment on issue #28:

```text
Canary Metro:
Approved maintenance window (UTC):
Tooling commit:
Pre-reboot boot_id:
Post-reboot boot_id:
Post-boot check: PASS/FAIL (all 17 sysctls, hashsize 32768, 3 canonical files)
Post-refill check: PASS/FAIL
Conntrack count / max after Mesh refill:
dmesg table-full / softnet / NIC / qdisc deltas since post-boot:
Agent last-export before/after:
Evidence report paths:
```

Record the outcome in `.scratch/pingmesh/go-live-verification.md` and update the
open issue #28 state after the real run. Until that recorded evidence exists,
issue #28 stays open, and fleet-wide reboot assumptions must not rely on this
runbook alone.

## If validation fails

- **Same boot id after reboot:** the Probe did not reboot; confirm the approved
  command and wait for the new `boot_id` within the deadline. Do not continue.
- **Missing `net.netfilter.*` values or sysctl/file drift at boot:** inspect
  `systemctl status systemd-modules-load systemd-sysctl`,
  `journalctl -b -u systemd-modules-load -u systemd-sysctl`,
  `/etc/modules-load.d/nf_conntrack.conf`, `/etc/modprobe.d/nf_conntrack.conf`
  and `/etc/sysctl.d/99-pingmesh-tuning.conf`. Fix boot ordering in a separate
  reviewed change, re-apply the canonical tuning to the canary, and rerun this
  canary reboot in a new approved window before relying on fleet reboots.
- **`nf_conntrack: table full` or rising NIC/qdisc/softnet counters after
  refill:** stop the canary rollout, keep issue #28 open, preserve the JSON
  reports, and investigate the host before any fleet reboot.
- **Agent inactive or `last-export` not advancing:** the Probe is not back in
  the Mesh; resolve the Agent/service issue before recording success.
