#!/usr/bin/env bash
# Runs ON a Controller VM, as root. Shipped and started by install-controller.sh;
# you do not run it by hand. Safe to run again: every step checks before it changes.
#
# Input: PM_STAGE, a directory holding what install-controller.sh copied up:
#   pingmesh  id_ed25519  inventory.csv  controller.toml  controller.nft
#   pingmesh-controller.service  pingmesh-controller-firewall.service
#   controller-clickhouse-tuning.sh
#
# It does NOT start the firewall: the caller does, with a safety timer (see
# install-controller.sh), so a wrong --admin-cidr cannot lock you out for good.
#
# PINGMESH_ROOT is a test hook: a prefix for every path written, so this script can be
# exercised against a scratch directory with stubbed system commands.
set -euo pipefail

R="${PINGMESH_ROOT:-}"
STAGE="${PM_STAGE:?PM_STAGE is not set}"
# What ClickHouse may use on this VM, in bytes (4 GiB). Written and verified by
# controller-clickhouse-tuning.sh below; repeated here for the visibility check.
CH_MEMORY_BYTES=4294967296
say() { printf '==> %s\n' "$*"; }
die() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }

[ "$(id -u)" = 0 ] || die "must run as root"

say "waiting for first-boot setup (cloud-init) to finish"
if command -v cloud-init >/dev/null 2>&1; then
  cloud-init status --wait >/dev/null 2>&1 || true
fi

say "installing ClickHouse"
if ! command -v clickhouse-server >/dev/null 2>&1; then
  export DEBIAN_FRONTEND=noninteractive
  apt-get update -qq
  apt-get install -y -qq apt-transport-https ca-certificates curl gnupg
  install -d -m 0755 "$R/usr/share/keyrings" "$R/etc/apt/sources.list.d"
  curl -fsSL https://packages.clickhouse.com/rpm/lts/repodata/repomd.xml.key \
    | gpg --dearmor --yes -o "$R/usr/share/keyrings/clickhouse-keyring.gpg"
  echo "deb [signed-by=/usr/share/keyrings/clickhouse-keyring.gpg] https://packages.clickhouse.com/deb stable main" \
    > "$R/etc/apt/sources.list.d/clickhouse.list"
  apt-get update -qq
  apt-get install -y -qq clickhouse-server clickhouse-client
fi

say "creating the pingmesh user and directories"
id pingmesh >/dev/null 2>&1 \
  || useradd --system --create-home --home-dir /var/lib/pingmesh --shell /usr/sbin/nologin pingmesh
install -d -m 0750 -o root -g pingmesh "$R/etc/pingmesh"
install -d -m 0700 -o pingmesh -g pingmesh "$R/var/lib/pingmesh"

say "configuring ClickHouse: a pingmesh user, reachable from this host only"
PW_FILE="$R/etc/pingmesh/clickhouse.password"
if [ ! -s "$PW_FILE" ]; then
  (umask 077; head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$PW_FILE")
fi
PW="$(cat "$PW_FILE")"
HASH="$(printf %s "$PW" | sha256sum | cut -d' ' -f1)"
install -d -m 0755 "$R/etc/clickhouse-server/users.d" "$R/etc/clickhouse-server/config.d"
cat > "$R/etc/clickhouse-server/users.d/pingmesh.xml" <<EOF
<clickhouse>
  <users>
    <pingmesh>
      <password_sha256_hex>$HASH</password_sha256_hex>
      <networks><ip>127.0.0.1</ip><ip>::1</ip></networks>
      <profile>default</profile>
      <quota>default</quota>
      <grants><query>GRANT ALL ON *.*</query></grants>
    </pingmesh>
  </users>
</clickhouse>
EOF
chmod 0640 "$R/etc/clickhouse-server/users.d/pingmesh.xml"
chown root:clickhouse "$R/etc/clickhouse-server/users.d/pingmesh.xml" 2>/dev/null || true
cat > "$R/etc/clickhouse-server/config.d/pingmesh-listen.xml" <<'EOF'
<clickhouse>
  <listen_host replace="replace">127.0.0.1</listen_host>
</clickhouse>
EOF
say "installing ClickHouse logging, retention and resource guardrails"
install -d -m 0755 "$R/usr/local/sbin"
install -m 0755 "$STAGE/controller-clickhouse-tuning.sh" "$R/usr/local/sbin/pingmesh-controller-clickhouse-tuning"
systemctl enable clickhouse-server >/dev/null 2>&1 || true
PINGMESH_ROOT="$R" bash "$R/usr/local/sbin/pingmesh-controller-clickhouse-tuning" \
  || die "ClickHouse tuning did not validate; the previous ClickHouse config was restored (journalctl -u clickhouse-server)"

# What ClickHouse thinks it has to spend. `max_server_memory_usage` is capped
# by the memory it can see, so a VM or a cgroup smaller than the budget
# silently lowers it, and the symptom shows up much later as a 500 on the
# busiest page. Say so here instead.
seen="$(curl -fsS --data-binary \
  "SELECT toUInt64(max(if(metric = 'CGroupMemoryTotal' AND value > 0, value, 0))),
          toUInt64(max(if(metric = 'OSMemoryTotal', value, 0)))
   FROM system.asynchronous_metrics FORMAT TSV" \
  http://127.0.0.1:8123/ 2>/dev/null || true)"
ch_sees="$(printf %s "$seen" | awk -F'\t' 'NF >= 2 { print ($1 > 0 && $1 < $2) ? $1 : $2 }')"
if [ -n "$ch_sees" ] && [ "$ch_sees" -gt 0 ] 2>/dev/null && [ "$ch_sees" -lt "$CH_MEMORY_BYTES" ]; then
  say "WARNING: ClickHouse can see only $((ch_sees / 1024 / 1024)) MiB of memory, less than the
    $((CH_MEMORY_BYTES / 1024 / 1024)) MiB this Controller asks for, so it will use about 90% of what it
    sees instead. Give the VM more memory, or lift whatever cgroup limit
    clickhouse-server runs under; the Triage view's 24h range is the first
    thing that stops working when this is low."
fi

say "installing the pingmesh binary"
install -m 0755 "$STAGE/pingmesh" "$R/usr/local/bin/pingmesh.new"
"$R/usr/local/bin/pingmesh.new" agent version >/dev/null 2>&1 \
  || die "the pingmesh binary does not run on this VM (it must be built for Linux x86_64; use the
static musl build from README step 1, which has no glibc dependency)"
mv -f "$R/usr/local/bin/pingmesh.new" "$R/usr/local/bin/pingmesh"

say "installing keys, inventory, config and units"
install -m 0600 -o pingmesh -g pingmesh "$STAGE/id_ed25519" "$R/etc/pingmesh/id_ed25519"
install -m 0640 -o root -g pingmesh "$STAGE/inventory.csv" "$R/etc/pingmesh/inventory.csv"
sed "s/@CLICKHOUSE_PASSWORD@/$PW/" "$STAGE/controller.toml" > "$R/etc/pingmesh/controller.toml.new"
chown root:pingmesh "$R/etc/pingmesh/controller.toml.new"
chmod 0640 "$R/etc/pingmesh/controller.toml.new"
mv -f "$R/etc/pingmesh/controller.toml.new" "$R/etc/pingmesh/controller.toml"
# An optional UI logo (install-controller.sh --logo): installed next to the config and named in [web].
for logo in "$STAGE"/logo.*; do
  [ -f "$logo" ] || continue
  dest="/etc/pingmesh/vultr-logo.${logo##*.}"
  install -m 0644 "$logo" "$R$dest"
  if ! grep -q '^\[web\]' "$R/etc/pingmesh/controller.toml"; then
    printf '\n[web]\nlogo_path = "%s"\n' "$dest" >> "$R/etc/pingmesh/controller.toml"
  fi
done
install -m 0644 "$STAGE/controller.nft" "$R/etc/pingmesh/controller.nft"
install -m 0644 "$STAGE/pingmesh-controller.service" "$R/etc/systemd/system/pingmesh-controller.service"
install -m 0644 "$STAGE/pingmesh-controller-firewall.service" "$R/etc/systemd/system/pingmesh-controller-firewall.service"
nft -c -f "$R/etc/pingmesh/controller.nft" || die "the firewall rules do not parse; not touching the firewall"
systemctl daemon-reload

say "starting the Controller"
systemctl enable pingmesh-controller >/dev/null 2>&1
systemctl restart pingmesh-controller
for _ in $(seq 1 60); do
  curl -fsS http://127.0.0.1:8080/api/probes >/dev/null 2>&1 && break
  sleep 1
done
if ! curl -fsS http://127.0.0.1:8080/api/probes >/dev/null 2>&1; then
  journalctl -u pingmesh-controller -n 30 --no-pager >&2 || true
  die "the Controller did not answer on :8080 (see the log above)"
fi
say "Controller is up"
