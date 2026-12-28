#!/usr/bin/env bash
# Installs a Pingmesh Controller on a VM made by `pingmesh-vultr controllers`.
# Run it from your workstation, from the repository root.
#
#   deploy/install-controller.sh pingmesh-deploy ewr          # full install (Primary first)
#   deploy/install-controller.sh pingmesh-deploy fra
#   deploy/install-controller.sh pingmesh-deploy ewr --inventory-only   # just push inventory.csv
#
# Full install: copies the pingmesh binary, the Controllers' SSH key, the inventory and the
# config; installs ClickHouse; starts the Controller; then turns the VM's firewall on behind a
# safety timer (below). Safe to run again; a re-run upgrades the binary and keeps the data.
#
# Options:
#   --binary PATH     the pingmesh binary (default: the static musl build,
#                     target/x86_64-unknown-linux-musl/release/pingmesh)
#   --host ADDR       the VM's address (default: <deploy-dir>/controllers/<metro>/address)
#   --ssh-identity F  the private key YOU log in with (default: ssh's own choice / ssh-agent)
#   --inventory-only  copy inventory.csv to the VM and stop (the Controller re-reads it every
#                     5 minutes; restart it to read it now). `pingmesh-vultr up` and `inventory`
#                     run this for you on every installed Controller.
#   --logo FILE       show this image (svg/png/webp/jpg) instead of the VULTR text in the UI's
#                     top-left corner; it is shown as is, so use a transparent one.
#                     Default: deploy/assets/vultr-logo.svg when that file exists in the repo.
#   --no-logo         keep the plain VULTR text even if the repo has a logo
#   --no-firewall     do not enable the VM's firewall (not recommended: the UI has no login)
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo="$(cd "$here/.." && pwd)"
die() { printf 'install-controller: %s\n' "$*" >&2; exit 1; }
say() { printf '==> %s\n' "$*"; }

[ $# -ge 2 ] || { sed -n '2,22p' "$0" | sed 's/^# \{0,1\}//'; exit 2; }
deploy="$1"; metro="$2"; shift 2
binary="$repo/target/x86_64-unknown-linux-musl/release/pingmesh"; host=""; identity=""; inv_only=0; firewall=1; logo=""; no_logo=0
while [ $# -gt 0 ]; do
  case "$1" in
    --binary) binary="${2:?}"; shift 2 ;;
    --host) host="${2:?}"; shift 2 ;;
    --ssh-identity) identity="${2:?}"; shift 2 ;;
    --inventory-only) inv_only=1; shift ;;
    --logo) logo="${2:?}"; shift 2 ;;
    --no-logo) no_logo=1; shift ;;
    --no-firewall) firewall=0; shift ;;
    *) die "unknown option $1" ;;
  esac
done

cdir="$deploy/controllers/$metro"
[ -d "$cdir" ] || die "$cdir not found: run 'pingmesh-vultr controllers' first (and use the same --out)"
[ -n "$host" ] || host="$(tr -d '[:space:]' < "$cdir/address")"
[ -n "$host" ] || die "no address for $metro"
[ -s "$deploy/inventory.csv" ] || die "$deploy/inventory.csv is missing or empty: run 'pingmesh-vultr up' first"

ssh_opts=(-o BatchMode=yes -o ConnectTimeout=10 -o StrictHostKeyChecking=accept-new)
[ -z "$identity" ] || ssh_opts+=(-i "$identity")
remote() { ssh "${ssh_opts[@]}" "root@$host" "$@"; }

say "waiting for SSH on $host (a new VM takes a minute or two)"
for i in $(seq 1 60); do
  remote true 2>/dev/null && break
  [ "$i" -lt 60 ] || die "cannot SSH to root@$host. Is your public key installed (--admin-key), and is this machine's address in --admin-cidr?"
  sleep 5
done

if [ "$inv_only" = 1 ]; then
  say "copying inventory.csv to $metro"
  scp -q "${ssh_opts[@]}" "$deploy/inventory.csv" "root@$host:/etc/pingmesh/inventory.csv.new"
  remote 'chown root:pingmesh /etc/pingmesh/inventory.csv.new && chmod 0640 /etc/pingmesh/inventory.csv.new && mv -f /etc/pingmesh/inventory.csv.new /etc/pingmesh/inventory.csv'
  say "done. The Controller re-reads it every reconcile round (5 min); to read it now:"
  echo "   ssh root@$host systemctl restart pingmesh-controller"
  exit 0
fi

[ -x "$binary" ] || die "$binary not found. Build it first (README step 1): deploy/build-release.sh"
[ -s "$deploy/keys/id_ed25519" ] || die "$deploy/keys/id_ed25519 not found: run 'pingmesh-vultr keygen' (the Controllers' key to the Probes)"
if [ -z "$logo" ] && [ "$no_logo" = 0 ] && [ -s "$here/assets/vultr-logo.svg" ]; then
  logo="$here/assets/vultr-logo.svg"
fi
[ "$no_logo" = 0 ] || logo=""
if [ -n "$logo" ]; then
  [ -s "$logo" ] || die "--logo $logo: file not found or empty"
  case "$logo" in *.svg|*.png|*.webp|*.jpg|*.jpeg) ;; *) die "--logo must be an .svg, .png, .webp or .jpg file" ;; esac
  head -c 200 "$logo" | grep -qi "<html\|<!doctype html" && die "--logo $logo is a web page, not an image (a browser may have saved the page: use 'Save link as' on the image URL)"
fi
for f in controller.toml controller.nft; do [ -s "$cdir/$f" ] || die "$cdir/$f missing"; done

stage="$(remote mktemp -d /root/pingmesh-stage.XXXXXX)"
# The stage holds the private key: remove it however this script ends.
trap 'remote rm -rf "$stage" >/dev/null 2>&1 || true' EXIT

say "copying files to $metro ($host)"
scp -q "${ssh_opts[@]}" \
  "$binary" \
  "$deploy/keys/id_ed25519" \
  "$deploy/inventory.csv" \
  "$cdir/controller.toml" "$cdir/controller.nft" \
  "$here/pingmesh-controller.service" "$here/pingmesh-controller-firewall.service" \
  "$here/controller-clickhouse-tuning.sh" \
  "root@$host:$stage/"
if [ -n "$logo" ]; then
  scp -q "${ssh_opts[@]}" "$logo" "root@$host:$stage/logo.${logo##*.}"
fi
remote "mv $stage/$(basename "$binary") $stage/pingmesh 2>/dev/null || true"

say "running setup on the VM (installs ClickHouse the first time; takes a few minutes)"
remote "PM_STAGE=$stage bash -s" < "$here/remote-setup-controller.sh"
# Tells `pingmesh-vultr up`/`inventory` that this Controller is there to receive inventory pushes.
: > "$cdir/installed"

if [ "$firewall" = 0 ]; then
  say "skipping the firewall (--no-firewall). The UI on :8080 and ClickHouse's host are NOT protected."
else
  say "turning the firewall on, with a 150 s safety timer that switches it off again"
  remote 'systemctl stop pingmesh-firewall-rollback.timer 2>/dev/null; systemctl reset-failed pingmesh-firewall-rollback 2>/dev/null; true'
  remote 'systemd-run --quiet --unit=pingmesh-firewall-rollback --on-active=150 /usr/sbin/nft delete table inet pingmesh_controller'
  # `enable --now` alone does nothing on a re-run (the unit is already active), so the new rules
  # would be copied but never loaded. Loading the file replaces the table atomically.
  remote 'systemctl enable pingmesh-controller-firewall && systemctl start pingmesh-controller-firewall && nft -f /etc/pingmesh/controller.nft'
  say "checking that you can still get in through the new rules"
  check="$(ssh "${ssh_opts[@]}" -o ConnectTimeout=15 "root@$host" 'systemctl stop pingmesh-firewall-rollback.timer && echo ok' 2>/dev/null || true)"
  if [ "$check" = ok ]; then
    say "firewall is on; the safety timer is cancelled"
  else
    cat >&2 <<EOF

WARNING: a fresh SSH connection from this machine was refused after the firewall came on.
Your address is probably not in the --admin-cidr you gave 'pingmesh-vultr controllers'.
The safety timer removes the rules in about 2 minutes, so you are not locked out.
Fix: re-run 'pingmesh-vultr controllers --admin-cidr <your address> ...' (it rewrites the
rules, it will not create VMs again), then run this script again.
EOF
    exit 1
  fi
fi

echo
say "Controller $metro is installed."
echo "   UI (from an --admin-cidr address):  http://$host:8080/"
echo "   logs:  ssh root@$host journalctl -u pingmesh-controller -f"
