#!/usr/bin/env bash
# Upgrade a running Pingmesh cluster to a new build: both Controllers, then every Probe.
#
#   deploy/upgrade-cluster.sh pingmesh-deploy --release v0.3.0    # a build published on GitHub
#   deploy/upgrade-cluster.sh pingmesh-deploy --binary ./pingmesh # a binary you already have
#   deploy/upgrade-cluster.sh pingmesh-deploy --build             # build it here first
#
# What it does, in this order (README, "Upgrading"):
#   1. Gets the binary (--release downloads it from the GitHub release and checks its SHA-256).
#   2. Each Controller, Primary first: copies it up, checks that it runs on the VM, keeps the old
#      one as /usr/local/bin/pingmesh.prev, swaps it in, restarts the service and waits for the UI
#      API to answer. If it does not come back, the old binary is put back and the script stops.
#      Config, data, keys and the firewall are NOT touched (unlike install-controller.sh).
#   3. Every Probe, in batches of at most --jobs concurrent SSH upgrades, by running
#      `pingmesh controller upgrade-agents` on the Primary (a failed batch stops later batches;
#      run this script again to carry on, a Probe that already has the build is simply installed again).
#
# Controllers go first because they read the current and the previous export format, so a
# half-upgraded fleet keeps working (ADR-0005).
#
# Options:
#   --release TAG      download pingmesh-linux-x86_64 from this GitHub release (e.g. v0.3.0)
#   --repo OWNER/NAME  the GitHub repository (default: asrvtr/pingmesh)
#   --binary PATH      use this static x86-64 Linux binary
#   --build            run deploy/build-release.sh and use its output
#   --controllers-only upgrade the Controllers and stop (Probes keep their old Agent)
#   --probes-only      only run the Probe rollout (the Controllers must already be upgraded)
#   --rollback         roll back the Probes only to the given older build, leaving the Controllers
#                      untouched; stops each Agent and removes only buffered windows/*.json
#                      (keeping config.json and last-export) before installing the older Agent
#   --metro METRO      with the rollout: just this Probe (a canary), e.g. --metro ewr
#   --jobs N           at most N concurrent Probe SSH upgrades (default: 4; 1 is sequential)
#   --force            reinstall on a Controller that already has this exact binary
#   --dry-run          download and check the binary, show what would happen, change nothing
#   --ssh-identity F   the private key YOU log in with (default: ssh's own choice / ssh-agent)
#
# --probes-only checks that every Controller already runs the build being rolled out (same SHA-256);
# it refuses otherwise, because an older Controller cannot read the new Agent export format.
#
# Roll back across the v1 -> v2 export format bump (v0.2.0 <-> v0.3.0) in reverse order:
#   1. Roll back the Probes first, while the newer Controllers still read the old export format:
#        deploy/upgrade-cluster.sh pingmesh-deploy --rollback --release v0.2.0
#      (or --binary ./pingmesh-v0.2.0). --rollback implies Probe-only: it uploads the older binary
#      to the Primary, stops each Probe's Agent, removes only <state-dir>/windows/*.json so the old
#      binary never meets a version 2 Window (with "protocol":"stamp") it cannot decode, keeps
#      config.json and last-export, and installs the older Agent. The Controllers are not changed.
#      "pingmesh agent export" only prints NDJSON; it does not drain or delete buffered Windows.
#   2. Then roll back the Controllers, Primary first:
#        deploy/upgrade-cluster.sh pingmesh-deploy --release v0.2.0 --controllers-only
#      Before starting an old Controller, clear its transition_progress and alert_progress rows
#      (or it fails to deserialize STAMP progress), and note that an old Controller re-rolling an
#      hour can drop STAMP directional histograms from windows_hourly. STAMP data in windows/other
#      tables is not deleted. Also, v0.2.0's Pair page/lost-Pings queries read windows and
#      lost_pings without a protocol filter and cannot deserialize STAMP rows (from source
#      inspection; no old binary was run): the Pair page and /api/pair fail (500) whenever a STAMP
#      row is in the selected two-hour history, including past v0.3.0 Windows until their 90-day
#      TTL. Delete protocol='stamp' rows from windows and lost_pings before starting the old
#      Controller if that is unacceptable, or keep v0.3.0.
#      Do not roll back only the Controllers while v0.3.0 Agents are running: v0.2.0 Controllers
#      reject the version 2 export and the Probes show Stale until roll-forward.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_dir="$(cd "$here/.." && pwd)"
die() { printf 'upgrade-cluster: %s\n' "$*" >&2; exit 1; }
say() { printf '==> %s\n' "$*"; }

[ $# -ge 1 ] || { sed -n '2,/^set -euo pipefail$/p' "$0" | sed '$d' | sed 's/^# \{0,1\}//'; exit 2; }
deploy="$1"; shift
release=""; slug="asrvtr/pingmesh"; binary=""; build=0; do_controllers=1; do_probes=1
rollback=0; only_metro=""; force=0; dry=0; identity=""; jobs=4
while [ $# -gt 0 ]; do
  case "$1" in
    --release) release="${2:?}"; shift 2 ;;
    --repo) slug="${2:?}"; shift 2 ;;
    --binary) binary="${2:?}"; shift 2 ;;
    --build) build=1; shift ;;
    --controllers-only) do_probes=0; shift ;;
    --probes-only) do_controllers=0; shift ;;
    --rollback) rollback=1; shift ;;
    --metro) only_metro="${2:?}"; shift 2 ;;
    --jobs) jobs="${2:?}"; shift 2 ;;
    --force) force=1; shift ;;
    --dry-run) dry=1; shift ;;
    --ssh-identity) identity="${2:?}"; shift 2 ;;
    *) die "unknown option $1" ;;
  esac
done
if [ "$rollback" = 1 ]; then
  [ "$do_probes" = 1 ] || die "--rollback rolls back the Probes only; do not combine it with --controllers-only"
  do_controllers=0
fi
[ "$do_controllers$do_probes" != "00" ] || die "--controllers-only and --probes-only together do nothing"
case "$jobs" in ''|*[!0-9]*) die "--jobs must be a positive integer" ;; esac
[ "$jobs" -ge 1 ] 2>/dev/null || die "--jobs must be at least 1"
n=0; [ -z "$release" ] || n=$((n+1)); [ -z "$binary" ] || n=$((n+1)); [ "$build" = 0 ] || n=$((n+1))
[ "$n" = 1 ] || die "say which build: exactly one of --release TAG, --binary PATH, --build"
[ -d "$deploy/controllers" ] || die "$deploy/controllers not found: use the --out directory of 'pingmesh-vultr'"

sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1" | cut -d' ' -f1; else shasum -a 256 "$1" | cut -d' ' -f1; fi; }

work="$(mktemp -d "${TMPDIR:-/tmp}/pingmesh-upgrade.XXXXXX")"
trap 'rm -rf "$work"' EXIT

# --- 1. the binary -----------------------------------------------------------------------------
if [ -n "$release" ]; then
  base="https://github.com/$slug/releases/download/$release"
  say "downloading $release from github.com/$slug"
  curl -fsSL -o "$work/pingmesh" "$base/pingmesh-linux-x86_64" || die "could not download $base/pingmesh-linux-x86_64 (is the release published? did its build finish?)"
  curl -fsSL -o "$work/pingmesh.sha256" "$base/pingmesh-linux-x86_64.sha256" || die "could not download the release's .sha256 file"
  want="$(cut -d' ' -f1 < "$work/pingmesh.sha256")"
  [ "$(sha256 "$work/pingmesh")" = "$want" ] || die "the download does not match its published SHA-256: not using it"
  say "checksum ok"
  bin="$work/pingmesh"
elif [ -n "$binary" ]; then
  [ -s "$binary" ] || die "$binary not found"
  bin="$binary"
else
  say "building (deploy/build-release.sh)"
  "$here/build-release.sh"
  bin="${CARGO_TARGET_DIR:-$repo_dir/target}/x86_64-unknown-linux-musl/release/pingmesh"
  [ -s "$bin" ] || die "the build did not produce $bin"
fi
new_sha="$(sha256 "$bin")"
say "new binary: sha256 ${new_sha:0:16}...  ($(wc -c < "$bin" | tr -d ' ') bytes)"

# --- the Controllers, Primary first --------------------------------------------------------------
ssh_opts=(-o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new)
[ -z "$identity" ] || ssh_opts+=(-i "$identity")
metros=(); primary=""
for d in "$deploy"/controllers/*/; do
  m="$(basename "$d")"
  [ -e "$d/installed" ] || continue
  if grep -q '^primary *= *true' "$d/controller.toml" 2>/dev/null; then primary="$m"; metros=("$m" ${metros[@]+"${metros[@]}"}); else metros+=("$m"); fi
done
[ -n "$primary" ] || die "no installed Primary Controller under $deploy/controllers (run install-controller.sh first; it marks a Controller installed)"
addr() { tr -d '[:space:]' < "$deploy/controllers/$1/address"; }
rexec() { local m="$1"; shift; ssh "${ssh_opts[@]}" "root@$(addr "$m")" "$@"; }

if [ "$do_controllers" = 1 ]; then
  for m in "${metros[@]}"; do
    host="$(addr "$m")"
    say "Controller $m ($host)"
    cur="$(rexec "$m" 'sha256sum /usr/local/bin/pingmesh | cut -d" " -f1; /usr/local/bin/pingmesh agent version' 2>/dev/null || true)"
    cur_sha="$(printf '%s\n' "$cur" | sed -n 1p)"
    echo "   running now: $(printf '%s\n' "$cur" | sed -n 2p)"
    if [ "$cur_sha" = "$new_sha" ] && [ "$force" = 0 ]; then
      echo "   already has this build (use --force to reinstall)"; continue
    fi
    if [ "$dry" = 1 ]; then echo "   (dry run) would install the new build here and restart pingmesh-controller"; continue; fi
    scp -q "${ssh_opts[@]}" "$bin" "root@$host:/usr/local/bin/pingmesh.new"
    ver="$(rexec "$m" 'chmod 0755 /usr/local/bin/pingmesh.new && /usr/local/bin/pingmesh.new agent version')" \
      || die "the new binary does not run on $m; nothing was changed there"
    echo "   new build: $ver"
    rexec "$m" 'cp -p /usr/local/bin/pingmesh /usr/local/bin/pingmesh.prev && mv -f /usr/local/bin/pingmesh.new /usr/local/bin/pingmesh && systemctl restart pingmesh-controller'
    # Up to 30 minutes: rebuilding a legacy table by time partition can copy
    # tens of millions of histogram rows before the API is available.
    ok=0
    for _ in $(seq 1 900); do
      if rexec "$m" 'curl -fsS -o /dev/null http://127.0.0.1:8080/api/probes' 2>/dev/null; then ok=1; break; fi
      sleep 2
    done
    if [ "$ok" = 0 ]; then
      say "Controller $m did not come back on the new build: putting the old one back"
      rexec "$m" 'mv -f /usr/local/bin/pingmesh.prev /usr/local/bin/pingmesh && systemctl restart pingmesh-controller' || true
      die "stopped at $m. Logs: ssh root@$host journalctl -u pingmesh-controller -n 50"
    fi
    echo "   up on the new build (the old one is kept as /usr/local/bin/pingmesh.prev)"
  done
fi

# --- the Probes, rolled out by the Primary --------------------------------------------------------
if [ "$do_probes" = 1 ]; then
  if [ "$dry" = 1 ]; then
    if [ "$rollback" = 1 ]; then
      say "(dry run) would upload the older binary to the Primary $primary, then roll back the Probes${only_metro:+ for $only_metro only} with --rollback (clearing buffered windows/*.json and keeping config.json/last-export) at up to $jobs concurrent upgrades; the Controllers are not touched"
    else
      say "(dry run) would now run the Probe rollout on the Primary $primary${only_metro:+ for $only_metro only} with at most $jobs concurrent upgrades"
    fi
  else
    extra=""; [ -z "$only_metro" ] || extra=" --metro $only_metro"
    if [ "$rollback" = 1 ]; then
      # Probe-first rollback: the Controllers stay on the newer build (which
      # reads the older Agent's export format); every Probe's buffered Windows
      # are cleared before its older Agent starts. Require the installed
      # Controllers to match each other so the Primary's format check covers both.
      first_sha=""
      for m in "${metros[@]}"; do
        cur_sha="$(rexec "$m" 'sha256sum /usr/local/bin/pingmesh | cut -d" " -f1' 2>/dev/null | head -n 1 || true)"
        [ -n "$cur_sha" ] || die "Controller $m did not answer; nothing was changed on the Probes"
        first_sha="${first_sha:-$cur_sha}"
        if [ "$cur_sha" != "$first_sha" ]; then
          die "Controllers $primary and $m are running different builds; bring them back in line before rolling back the Probes"
        fi
        cur_ver="$(rexec "$m" '/usr/local/bin/pingmesh agent version' 2>/dev/null | head -n 1 || true)"
        echo "   Controller $m stays on: ${cur_ver:-unknown} (${cur_sha:0:16}...)"
      done
      say "rolling the Probes back to the older Agent, up to $jobs at a time, from the Primary $primary"
      echo "   (each Agent is stopped and its buffered windows/*.json removed; config.json and last-export are kept)"
      scp -q "${ssh_opts[@]}" "$bin" "root@$(addr "$primary"):/usr/local/bin/pingmesh.rollback" \
        || die "could not copy the older binary to the Primary; nothing was changed on the Probes"
      rexec "$primary" 'chmod 0755 /usr/local/bin/pingmesh.rollback'
      set +e
      rexec "$primary" "runuser -u pingmesh -- env HOME=/var/lib/pingmesh /usr/local/bin/pingmesh controller upgrade-agents --config /etc/pingmesh/controller.toml --binary /usr/local/bin/pingmesh.rollback --rollback$extra --jobs $jobs"
      rc=$?
      set -e
      rexec "$primary" 'rm -f /usr/local/bin/pingmesh.rollback' || true
      [ "$rc" = 0 ] || die "the Probe rollback stopped; Probes in later batches still run the newer Agent. Fix it and re-run."
    else
      # --probes-only: refuse unless every Controller already runs the build
      # being rolled out. An older Controller rejects a newer export format
      # and the Probes show Stale. (A full run just upgraded the Controllers.)
      if [ "$do_controllers" = 0 ]; then
        for m in "${metros[@]}"; do
          cur_sha="$(rexec "$m" 'sha256sum /usr/local/bin/pingmesh | cut -d" " -f1' 2>/dev/null | head -n 1 || true)"
          if [ "$cur_sha" != "$new_sha" ]; then
            die "Controller $m is not running the build being rolled out (has ${cur_sha:-unknown}, expected ${new_sha:0:16}...); upgrade the Controllers first (run without --probes-only)"
          fi
        done
      fi
      say "rolling the Agent out to the Probes, up to $jobs at a time, from the Primary $primary"
      echo "   (a failed batch stops later batches; run this script again once it is fixed)"
      rexec "$primary" "runuser -u pingmesh -- env HOME=/var/lib/pingmesh /usr/local/bin/pingmesh controller upgrade-agents --config /etc/pingmesh/controller.toml$extra --jobs $jobs" \
        || die "the Probe rollout stopped; Probes in later batches still run the old Agent. Fix it and re-run."
    fi
  fi
fi

echo
say "done. Check the UI (Probes page) at http://$(addr "$primary"):8080/probes"
