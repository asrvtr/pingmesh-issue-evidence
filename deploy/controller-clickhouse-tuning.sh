#!/usr/bin/env bash
# pingmesh-controller-clickhouse-tuning: install and verify Pingmesh's ClickHouse
# logging, retention and resource guardrails on a Controller VM.
#
# New Controllers get this from remote-setup-controller.sh (which installs it at
# /usr/local/sbin/pingmesh-controller-clickhouse-tuning and runs it on every
# install/re-install). Safe to repeat; --check verifies without changing anything.
#
# Files written under /etc/clickhouse-server:
#   config.d/pingmesh-memory.xml       server memory budget
#   config.d/pingmesh-logging.xml      normal logging, system-log TTLs, no trace logs
#   config.d/pingmesh-guardrails.xml   query concurrency, background workers, async inserts
#   users.d/pingmesh-limits.xml        per-query and per-user memory limits
#
# The values are conservative starting points for the measured 4 vCPU / 8 GiB
# Controller VM (issue #31); they are deliberately explicit so they can be
# benchmarked and adjusted here. Before restarting ClickHouse the merged config
# is validated with clickhouse-extract-from-config; after restarting the
# effective values are read back from system.server_settings / system.settings.
# A failed validation, restart or read-back restores the previous config and
# restarts ClickHouse.
#
# Usage: pingmesh-controller-clickhouse-tuning [--check]
#   --check   verify the persisted files and effective settings; change nothing
#
# PINGMESH_ROOT prefixes filesystem paths (for tests); leave unset on a Controller.
set -euo pipefail

ROOT=${PINGMESH_ROOT:-}
CONFIG_DIR=$ROOT/etc/clickhouse-server/config.d
USERS_DIR=$ROOT/etc/clickhouse-server/users.d
SERVER_CONFIG=$ROOT/etc/clickhouse-server/config.xml
USERS_CONFIG=$ROOT/etc/clickhouse-server/users.xml
BACKUP_ROOT=$ROOT/etc/clickhouse-server/pingmesh-config-backup

# Starting values for a 4 vCPU / 8 GiB Controller (issue #31, stages 3 and 4).
# See README.md "Controller ClickHouse tuning" for the benchmarkable ranges.
SERVER_MEMORY_BYTES=4294967296          # 4 GiB server budget (range 4-5 GiB)
PER_QUERY_MEMORY_BYTES=2147483648       # 2 GiB per query
PER_USER_MEMORY_BYTES=4294967296        # 4 GiB per user
MAX_CONCURRENT_QUERIES=16               # range 16-32
BACKGROUND_POOL_SIZE=4
# ClickHouse's MergeTree sanity check refuses to start when these free-entry
# thresholds (stock defaults 20 and 25) exceed the background pool's concurrency
# slots: background_pool_size * background_merges_mutations_concurrency_ratio
# (4 * 2 = 8). Keep both within that headroom.
MERGE_TREE_MUTATION_FREE_ENTRIES=4
MERGE_TREE_OPTIMIZE_ENTIRE_PARTITION_FREE_ENTRIES=4
ASYNC_INSERT_THREADS=4
CACHE_BYTES=268435456                   # 256 MiB each (range 256-512 MiB)
ASYNC_METRICS_PERIOD_S=60               # range 30-60 seconds

CONFIG_FILES=(pingmesh-memory.xml pingmesh-logging.xml pingmesh-guardrails.xml)
USER_FILES=(pingmesh-limits.xml)

usage() {
  sed -n '2,26p' "$0" | sed 's/^# \{0,1\}//'
}

expected_memory() {
  cat <<EOF
<clickhouse>
  <!-- What the database may use on a Controller VM, which has at least 8 GB
       (deploy/pingmesh-vultr, CONTROLLER_MIN_RAM_MB): 4 GiB, leaving the rest
       for the Controller process (a hundred MB or so, even reading a day of
       a wide Mesh), the OS, and the page cache ClickHouse reads its marks
       and parts through.

       Without this ClickHouse takes 90% of whatever memory it believes it
       has, and what it believes is not always the VM: a cgroup limit on the
       service, or a VM smaller than the provisioner asked for, leaves it a
       few hundred MiB, and the only sign of it is one line in its own log.
       Every read then has to fit in what is left after the server's own
       resident set, and the Triage view's 24h range answers
       "Code: 241 ... MEMORY_LIMIT_EXCEEDED" rather than loading. Writing
       the budget here makes it one thing to read, review and change.

       ClickHouse takes the LOWER of this and (the memory it sees x
       max_server_memory_usage_to_ram_ratio), so this cannot conjure memory
       that is not there; the install reports what it actually sees. -->
  <max_server_memory_usage>${SERVER_MEMORY_BYTES}</max_server_memory_usage>
</clickhouse>
EOF
}

expected_logging() {
  local period="$ASYNC_METRICS_PERIOD_S"
  cat <<EOF
<clickhouse>
  <!-- Normal operation logs at information, not trace. Trace/debug logging is
       turned on only during an investigation by editing these files (or
       dropping a temporary config.d file). -->
  <logger>
    <level>information</level>
  </logger>

  <!-- Keep system logs for 7-14 days; query_log is kept longer because it is
       what investigations and cost measurements read. ClickHouse recreates a
       system-log table when its engine/TTL changes and keeps the old one as
       <table>_0; drop old *_0 tables by hand once their contents are unneeded. -->
  <text_log>
    <level>information</level>
    <ttl>event_date + INTERVAL 7 DAY DELETE</ttl>
  </text_log>
  <query_log>
    <ttl>event_date + INTERVAL 30 DAY DELETE</ttl>
  </query_log>
  <query_thread_log>
    <ttl>event_date + INTERVAL 7 DAY DELETE</ttl>
  </query_thread_log>
  <query_views_log>
    <ttl>event_date + INTERVAL 7 DAY DELETE</ttl>
  </query_views_log>
  <part_log>
    <ttl>event_date + INTERVAL 14 DAY DELETE</ttl>
  </part_log>
  <metric_log>
    <ttl>event_date + INTERVAL 7 DAY DELETE</ttl>
  </metric_log>
  <error_log>
    <ttl>event_date + INTERVAL 14 DAY DELETE</ttl>
  </error_log>
  <asynchronous_metric_log>
    <ttl>event_date + INTERVAL 7 DAY DELETE</ttl>
  </asynchronous_metric_log>
  <asynchronous_insert_log>
    <ttl>event_date + INTERVAL 7 DAY DELETE</ttl>
  </asynchronous_insert_log>

  <!-- Only for profiling sessions; the default config enables both. -->
  <trace_log remove="remove"/>
  <processors_profile_log remove="remove"/>

  <asynchronous_metrics_update_period_s>${period}</asynchronous_metrics_update_period_s>
</clickhouse>
EOF
}

expected_guardrails() {
  cat <<EOF
<clickhouse>
  <!-- Resource guardrails for a 4 vCPU / 8 GiB Controller, leaving headroom for
       the Controller process and the OS. Starting values, not hard limits of the
       design: benchmark them and adjust here. -->
  <max_concurrent_queries>${MAX_CONCURRENT_QUERIES}</max_concurrent_queries>
  <background_pool_size>${BACKGROUND_POOL_SIZE}</background_pool_size>
  <async_insert_threads>${ASYNC_INSERT_THREADS}</async_insert_threads>

  <!-- ClickHouse validates these at startup against the background pool's
       concurrency slots (background_pool_size * ratio, stock ratio 2, so 8).
       The stock defaults (20 and 25) are above 8 and make ClickHouse refuse
       to start with background_pool_size=4. -->
  <merge_tree>
    <number_of_free_entries_in_pool_to_execute_mutation>${MERGE_TREE_MUTATION_FREE_ENTRIES}</number_of_free_entries_in_pool_to_execute_mutation>
    <number_of_free_entries_in_pool_to_execute_optimize_entire_partition>${MERGE_TREE_OPTIMIZE_ENTIRE_PARTITION_FREE_ENTRIES}</number_of_free_entries_in_pool_to_execute_optimize_entire_partition>
  </merge_tree>

  <!-- Uncompressed block cache, MergeTree mark cache and primary-index cache. -->
  <uncompressed_cache_size>${CACHE_BYTES}</uncompressed_cache_size>
  <mark_cache_size>${CACHE_BYTES}</mark_cache_size>
  <primary_index_cache_size>${CACHE_BYTES}</primary_index_cache_size>
</clickhouse>
EOF
}

expected_limits() {
  cat <<EOF
<clickhouse>
  <profiles>
    <default>
      <!-- The pingmesh user (and the local default user) use the default
           profile. Keep a single query below 2 GiB and the user below 4 GiB. -->
      <max_memory_usage>${PER_QUERY_MEMORY_BYTES}</max_memory_usage>
      <max_memory_usage_for_user>${PER_USER_MEMORY_BYTES}</max_memory_usage_for_user>
    </default>
  </profiles>
</clickhouse>
EOF
}

extract_config() {
  local cfg="$1"; shift
  if command -v clickhouse-extract-from-config >/dev/null 2>&1; then
    clickhouse-extract-from-config --config-file "$cfg" "$@"
  elif command -v clickhouse >/dev/null 2>&1; then
    clickhouse extract-from-config --config-file "$cfg" "$@"
  else
    echo "pingmesh-controller-clickhouse-tuning: clickhouse-extract-from-config not found" >&2
    return 127
  fi
}

check_key() {
  local cfg="$1" key="$2" want="$3" got
  if ! got="$(extract_config "$cfg" --key "$key" 2>/dev/null)"; then
    echo "pingmesh-controller-clickhouse-tuning: $cfg: cannot read $key (invalid config?)" >&2
    return 1
  fi
  if [ "$got" != "$want" ]; then
    echo "pingmesh-controller-clickhouse-tuning: $key is '$got', expected '$want'" >&2
    return 1
  fi
}

check_absent() {
  local cfg="$1" key="$2" got
  if ! got="$(extract_config "$cfg" --try --key "$key" 2>/dev/null)"; then
    echo "pingmesh-controller-clickhouse-tuning: $cfg: cannot check $key (invalid config?)" >&2
    return 1
  fi
  if [ -n "$got" ]; then
    echo "pingmesh-controller-clickhouse-tuning: $key is still configured ($got), expected it disabled" >&2
    return 1
  fi
}

validate_config() {
  local fail=0
  check_key "$SERVER_CONFIG" max_server_memory_usage "$SERVER_MEMORY_BYTES" || fail=1
  check_key "$SERVER_CONFIG" logger.level information || fail=1
  check_key "$SERVER_CONFIG" text_log.level information || fail=1
  check_key "$SERVER_CONFIG" text_log.ttl "event_date + INTERVAL 7 DAY DELETE" || fail=1
  check_key "$SERVER_CONFIG" query_log.ttl "event_date + INTERVAL 30 DAY DELETE" || fail=1
  check_key "$SERVER_CONFIG" query_thread_log.ttl "event_date + INTERVAL 7 DAY DELETE" || fail=1
  check_key "$SERVER_CONFIG" query_views_log.ttl "event_date + INTERVAL 7 DAY DELETE" || fail=1
  check_key "$SERVER_CONFIG" part_log.ttl "event_date + INTERVAL 14 DAY DELETE" || fail=1
  check_key "$SERVER_CONFIG" metric_log.ttl "event_date + INTERVAL 7 DAY DELETE" || fail=1
  check_key "$SERVER_CONFIG" error_log.ttl "event_date + INTERVAL 14 DAY DELETE" || fail=1
  check_key "$SERVER_CONFIG" asynchronous_metric_log.ttl "event_date + INTERVAL 7 DAY DELETE" || fail=1
  check_key "$SERVER_CONFIG" asynchronous_insert_log.ttl "event_date + INTERVAL 7 DAY DELETE" || fail=1
  check_key "$SERVER_CONFIG" asynchronous_metrics_update_period_s "$ASYNC_METRICS_PERIOD_S" || fail=1
  check_key "$SERVER_CONFIG" max_concurrent_queries "$MAX_CONCURRENT_QUERIES" || fail=1
  check_key "$SERVER_CONFIG" background_pool_size "$BACKGROUND_POOL_SIZE" || fail=1
  check_key "$SERVER_CONFIG" merge_tree.number_of_free_entries_in_pool_to_execute_mutation "$MERGE_TREE_MUTATION_FREE_ENTRIES" || fail=1
  check_key "$SERVER_CONFIG" merge_tree.number_of_free_entries_in_pool_to_execute_optimize_entire_partition "$MERGE_TREE_OPTIMIZE_ENTIRE_PARTITION_FREE_ENTRIES" || fail=1
  check_key "$SERVER_CONFIG" async_insert_threads "$ASYNC_INSERT_THREADS" || fail=1
  check_key "$SERVER_CONFIG" uncompressed_cache_size "$CACHE_BYTES" || fail=1
  check_key "$SERVER_CONFIG" mark_cache_size "$CACHE_BYTES" || fail=1
  check_key "$SERVER_CONFIG" primary_index_cache_size "$CACHE_BYTES" || fail=1
  check_absent "$SERVER_CONFIG" trace_log || fail=1
  check_absent "$SERVER_CONFIG" processors_profile_log || fail=1
  check_key "$USERS_CONFIG" profiles.default.max_memory_usage "$PER_QUERY_MEMORY_BYTES" || fail=1
  check_key "$USERS_CONFIG" profiles.default.max_memory_usage_for_user "$PER_USER_MEMORY_BYTES" || fail=1
  return "$fail"
}

query_ch() {
  curl -fsS --data-binary "$1" http://127.0.0.1:8123/ 2>/dev/null
}

check_row() {
  local rows="$1" name="$2" want="$3" got
  got="$(printf '%s\n' "$rows" | awk -F '\t' -v n="$name" '$1 == n { print $2; exit }')"
  if [ "$got" != "$want" ]; then
    echo "pingmesh-controller-clickhouse-tuning: effective $name is '${got:-missing}', expected '$want'" >&2
    return 1
  fi
}

verify_effective() {
  local fail=0 rows mem
  rows="$(query_ch "SELECT name, value FROM system.server_settings WHERE name IN ('max_server_memory_usage','max_concurrent_queries','background_pool_size','async_insert_threads','uncompressed_cache_size','mark_cache_size','primary_index_cache_size','asynchronous_metrics_update_period_s') FORMAT TSV" || true)"
  # system.server_settings reports the live hard limit, which is min(configured
  # budget, what ClickHouse can see x 0.9). A smaller positive value means a
  # cgroup/VM capped it; remote-setup-controller.sh warns about that separately.
  mem="$(printf '%s\n' "$rows" | awk -F '\t' '$1 == "max_server_memory_usage" { print $2; exit }')"
  case "$mem" in
    ''|*[!0-9]*|0)
      echo "pingmesh-controller-clickhouse-tuning: effective max_server_memory_usage is '${mem:-missing}', expected 1..$SERVER_MEMORY_BYTES" >&2
      fail=1
      ;;
    *)
      if [ "$mem" -gt "$SERVER_MEMORY_BYTES" ]; then
        echo "pingmesh-controller-clickhouse-tuning: effective max_server_memory_usage is '$mem', above the $SERVER_MEMORY_BYTES budget" >&2
        fail=1
      elif [ "$mem" -lt "$SERVER_MEMORY_BYTES" ]; then
        echo "WARNING: ClickHouse effective max_server_memory_usage is $mem bytes, below the $SERVER_MEMORY_BYTES budget (cgroup/VM memory limit)" >&2
      fi
      ;;
  esac
  check_row "$rows" max_concurrent_queries "$MAX_CONCURRENT_QUERIES" || fail=1
  check_row "$rows" background_pool_size "$BACKGROUND_POOL_SIZE" || fail=1
  check_row "$rows" async_insert_threads "$ASYNC_INSERT_THREADS" || fail=1
  check_row "$rows" uncompressed_cache_size "$CACHE_BYTES" || fail=1
  check_row "$rows" mark_cache_size "$CACHE_BYTES" || fail=1
  check_row "$rows" primary_index_cache_size "$CACHE_BYTES" || fail=1
  check_row "$rows" asynchronous_metrics_update_period_s "$ASYNC_METRICS_PERIOD_S" || fail=1

  rows="$(query_ch "SELECT name, value FROM system.merge_tree_settings WHERE name IN ('number_of_free_entries_in_pool_to_execute_mutation','number_of_free_entries_in_pool_to_execute_optimize_entire_partition') FORMAT TSV" || true)"
  check_row "$rows" number_of_free_entries_in_pool_to_execute_mutation "$MERGE_TREE_MUTATION_FREE_ENTRIES" || fail=1
  check_row "$rows" number_of_free_entries_in_pool_to_execute_optimize_entire_partition "$MERGE_TREE_OPTIMIZE_ENTIRE_PARTITION_FREE_ENTRIES" || fail=1

  rows="$(query_ch "SELECT name, value FROM system.settings WHERE name IN ('max_memory_usage','max_memory_usage_for_user') FORMAT TSV" || true)"
  check_row "$rows" max_memory_usage "$PER_QUERY_MEMORY_BYTES" || fail=1
  check_row "$rows" max_memory_usage_for_user "$PER_USER_MEMORY_BYTES" || fail=1
  if [ "$fail" != 0 ]; then
    echo "pingmesh-controller-clickhouse-tuning: ClickHouse did not report the tuned settings as effective" >&2
  fi
  return "$fail"
}

ping_ok() {
  curl -fsS http://127.0.0.1:8123/ping >/dev/null 2>&1
}

wait_ready() {
  local i
  for i in $(seq 1 60); do
    ping_ok && return 0
    sleep 1
  done
  return 1
}

backup_existing() {
  local any=0 f
  for f in "${CONFIG_FILES[@]}"; do
    if [ -e "$CONFIG_DIR/$f" ]; then any=1; fi
  done
  for f in "${USER_FILES[@]}"; do
    if [ -e "$USERS_DIR/$f" ]; then any=1; fi
  done
  [ "$any" = 1 ] || return 0
  backup_dir="$BACKUP_ROOT/$(date -u +%Y%m%dT%H%M%SZ)-$$"
  install -d -m 0755 "$backup_dir/config.d" "$backup_dir/users.d"
  for f in "${CONFIG_FILES[@]}"; do
    if [ -e "$CONFIG_DIR/$f" ]; then cp -p "$CONFIG_DIR/$f" "$backup_dir/config.d/$f"; fi
  done
  for f in "${USER_FILES[@]}"; do
    if [ -e "$USERS_DIR/$f" ]; then cp -p "$USERS_DIR/$f" "$backup_dir/users.d/$f"; fi
  done
}

installed_file() {
  install -m 0644 "$1" "$2.new"
  mv -f "$2.new" "$2"
}

rollback_files() {
  local f
  for f in "${CONFIG_FILES[@]}"; do
    if [ -n "$backup_dir" ] && [ -e "$backup_dir/config.d/$f" ]; then
      installed_file "$backup_dir/config.d/$f" "$CONFIG_DIR/$f"
    elif [ "$changed" = 1 ]; then
      rm -f "$CONFIG_DIR/$f"
    fi
  done
  for f in "${USER_FILES[@]}"; do
    if [ -n "$backup_dir" ] && [ -e "$backup_dir/users.d/$f" ]; then
      installed_file "$backup_dir/users.d/$f" "$USERS_DIR/$f"
    elif [ "$changed" = 1 ]; then
      rm -f "$USERS_DIR/$f"
    fi
  done
  if [ "${restarted:-0}" = 1 ]; then
    systemctl restart clickhouse-server >/dev/null 2>&1 || true
  fi
}

apply_files() {
  local f
  install -d -m 0755 "$CONFIG_DIR" "$USERS_DIR"
  for f in "${CONFIG_FILES[@]}"; do
    installed_file "$tmp/config.d/$f" "$CONFIG_DIR/$f"
  done
  for f in "${USER_FILES[@]}"; do
    installed_file "$tmp/users.d/$f" "$USERS_DIR/$f"
  done
}

main() {
  local mode="${1:-apply}" f fail
  if [ $# -gt 1 ]; then
    echo "usage: pingmesh-controller-clickhouse-tuning [--check]" >&2
    exit 2
  fi
  case "$mode" in
    apply|--check) ;;
    -h|--help) usage; exit 0 ;;
    *) echo "usage: pingmesh-controller-clickhouse-tuning [--check]" >&2; exit 2 ;;
  esac
  if [ "$(id -u)" != 0 ]; then
    echo "pingmesh-controller-clickhouse-tuning: must run as root" >&2
    exit 1
  fi
  [ "$mode" = apply ] || mode=check

  tmp="$(mktemp -d "${TMPDIR:-/tmp}/pingmesh-ch-tuning.XXXXXX")"
  trap cleanup EXIT
  install -d -m 0755 "$tmp/config.d" "$tmp/users.d"
  expected_memory > "$tmp/config.d/pingmesh-memory.xml"
  expected_logging > "$tmp/config.d/pingmesh-logging.xml"
  expected_guardrails > "$tmp/config.d/pingmesh-guardrails.xml"
  expected_limits > "$tmp/users.d/pingmesh-limits.xml"

  if [ "$mode" = check ]; then
    fail=0
    for f in "${CONFIG_FILES[@]}"; do
      if ! cmp -s "$tmp/config.d/$f" "$CONFIG_DIR/$f"; then
        echo "pingmesh-controller-clickhouse-tuning: $CONFIG_DIR/$f is missing or differs" >&2
        fail=1
      fi
    done
    for f in "${USER_FILES[@]}"; do
      if ! cmp -s "$tmp/users.d/$f" "$USERS_DIR/$f"; then
        echo "pingmesh-controller-clickhouse-tuning: $USERS_DIR/$f is missing or differs" >&2
        fail=1
      fi
    done
    validate_config || fail=1
    verify_effective || fail=1
    if [ "$fail" = 0 ]; then
      echo "pingmesh-controller-clickhouse-tuning: ClickHouse tuning is installed and effective"
    fi
    return "$fail"
  fi

  changed=0
  for f in "${CONFIG_FILES[@]}"; do
    cmp -s "$tmp/config.d/$f" "$CONFIG_DIR/$f" || changed=1
  done
  for f in "${USER_FILES[@]}"; do
    cmp -s "$tmp/users.d/$f" "$USERS_DIR/$f" || changed=1
  done

  if [ "$changed" = 1 ]; then
    backup_existing
    rollback_needed=1
    apply_files
  fi
  if ! validate_config; then
    echo "pingmesh-controller-clickhouse-tuning: merged ClickHouse config failed validation; not restarting with it" >&2
    exit 1
  fi
  if [ "$changed" = 1 ] || ! ping_ok; then
    restarted=1
    if ! systemctl restart clickhouse-server; then
      echo "pingmesh-controller-clickhouse-tuning: clickhouse-server failed to restart" >&2
      exit 1
    fi
    if ! wait_ready; then
      echo "pingmesh-controller-clickhouse-tuning: ClickHouse did not come up after restart" >&2
      exit 1
    fi
  fi
  if ! verify_effective; then
    echo "pingmesh-controller-clickhouse-tuning: effective settings did not match; rolling back" >&2
    exit 1
  fi
  rollback_needed=0
  changed=0
  if [ -n "${backup_dir:-}" ]; then
    echo "pingmesh-controller-clickhouse-tuning: ClickHouse tuning applied; previous config saved in $backup_dir"
  else
    echo "pingmesh-controller-clickhouse-tuning: ClickHouse tuning applied and verified"
  fi
}

tmp=""
backup_dir=""
changed=0
restarted=0
rollback_needed=0
cleanup() {
  local status=$?
  trap - EXIT
  if [ "$rollback_needed" = 1 ]; then
    echo "pingmesh-controller-clickhouse-tuning: restoring the previous ClickHouse config" >&2
    rollback_needed=0
    rollback_files
  fi
  [ -n "$tmp" ] && rm -rf "$tmp"
  exit "$status"
}

main "$@"
