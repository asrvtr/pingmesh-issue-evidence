#!/bin/sh
# pingmesh-probe-reboot-evidence: read-only snapshot for issue #28's canary reboot check.
#
# Runs ON a Probe and changes nothing. Every value comes from /proc, /sys, the
# canonical tuning files, or read-only commands. It prints `r<TAB>key<TAB>value`
# lines; unreadable sources print `na` rather than failing the collection. The
# operator-side deploy/collect-probe-reboot-evidence runs this together with
# `deploy/probe-tuning.sh --check` and turns the snapshot into PASS/FAIL checks
# and a JSON evidence record.
#
# Use it before the reboot, immediately after the Probe is back, and after the
# Mesh has refilled (see docs/runbooks/probe-tuning-reboot.md).
#
# PINGMESH_ROOT prefixes filesystem paths (for tests); leave unset on a Probe.
set -eu

ROOT=${PINGMESH_ROOT:-}
STATE=${PINGMESH_AGENT_STATE:-$ROOT/var/lib/pingmesh-agent}

emit() {
    printf 'r\t%s\t%s\n' "$1" "$2"
}

trim() {
    tr '\n' ' ' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//;s/[[:space:]]\{1,\}/ /g'
}

file_val() {
    if [ -r "$2" ]; then
        v=$(trim < "$2" 2>/dev/null) || v=''
        if [ -n "$v" ]; then emit "$1" "$v"; else emit "$1" na; fi
    else
        emit "$1" na
    fi
}

sha256() {
    if [ ! -r "$1" ]; then
        printf 'na'
        return
    fi
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" 2>/dev/null | awk '{print $1}' || printf 'na'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" 2>/dev/null | awk '{print $1}' || printf 'na'
    else
        printf 'na'
    fi
}

numsum() {
    name=$1
    total=0
    seen=0
    for f in $2; do
        if [ -r "$f" ]; then
            v=$(tr -cd '0-9' < "$f" 2>/dev/null) || v=''
            if [ -n "$v" ]; then total=$((total + v)); seen=1; fi
        fi
    done
    if [ "$seen" = 1 ]; then emit "$name" "$total"; else emit "$name" na; fi
}

emit_sysctl() {
    key=$1
    file=$ROOT/proc/sys/$2
    if [ -r "$file" ]; then
        v=$(trim < "$file" 2>/dev/null) || v=''
        if [ -n "$v" ]; then emit "sysctl:$key" "$v"; else emit "sysctl:$key" na; fi
    else
        emit "sysctl:$key" na
    fi
}

emit schema 1
file_val boot_id "$ROOT/proc/sys/kernel/random/boot_id"
if [ -r "$ROOT/proc/uptime" ]; then
    v=$(awk '{print int($1)}' "$ROOT/proc/uptime" 2>/dev/null) || v=''
    if [ -n "$v" ]; then emit uptime_seconds "$v"; else emit uptime_seconds na; fi
else
    emit uptime_seconds na
fi
file_val kernel "$ROOT/proc/sys/kernel/osrelease"
file_val hostname "$ROOT/proc/sys/kernel/hostname"

if [ -d "$ROOT/sys/module/nf_conntrack" ] ||
    grep -q '^nf_conntrack ' "$ROOT/proc/modules" 2>/dev/null; then
    emit module_loaded 1
else
    emit module_loaded 0
fi
if [ -r "$ROOT/sys/module/nf_conntrack/parameters/hashsize" ]; then
    v=$(tr -d '[:space:]' < "$ROOT/sys/module/nf_conntrack/parameters/hashsize" 2>/dev/null) || v=''
    if [ -n "$v" ]; then emit hashsize "$v"; else emit hashsize na; fi
else
    emit hashsize na
fi

# The same 17 keys deploy/probe-tuning.sh verifies. Values are the running
# kernel's, read directly under /proc/sys, independently of `sysctl --system`.
emit_sysctl net.netfilter.nf_conntrack_max net/netfilter/nf_conntrack_max
emit_sysctl net.netfilter.nf_conntrack_buckets net/netfilter/nf_conntrack_buckets
emit_sysctl net.netfilter.nf_conntrack_tcp_timeout_established net/netfilter/nf_conntrack_tcp_timeout_established
emit_sysctl net.netfilter.nf_conntrack_tcp_timeout_time_wait net/netfilter/nf_conntrack_tcp_timeout_time_wait
emit_sysctl net.netfilter.nf_conntrack_tcp_timeout_fin_wait net/netfilter/nf_conntrack_tcp_timeout_fin_wait
emit_sysctl net.netfilter.nf_conntrack_tcp_timeout_close net/netfilter/nf_conntrack_tcp_timeout_close
emit_sysctl net.netfilter.nf_conntrack_tcp_timeout_syn_sent net/netfilter/nf_conntrack_tcp_timeout_syn_sent
emit_sysctl net.netfilter.nf_conntrack_tcp_timeout_syn_recv net/netfilter/nf_conntrack_tcp_timeout_syn_recv
emit_sysctl net.netfilter.nf_conntrack_tcp_timeout_last_ack net/netfilter/nf_conntrack_tcp_timeout_last_ack
emit_sysctl net.netfilter.nf_conntrack_udp_timeout net/netfilter/nf_conntrack_udp_timeout
emit_sysctl net.netfilter.nf_conntrack_icmp_timeout net/netfilter/nf_conntrack_icmp_timeout
emit_sysctl net.netfilter.nf_conntrack_generic_timeout net/netfilter/nf_conntrack_generic_timeout
emit_sysctl net.ipv4.tcp_max_syn_backlog net/ipv4/tcp_max_syn_backlog
emit_sysctl net.core.netdev_max_backlog net/core/netdev_max_backlog
emit_sysctl net.ipv4.tcp_max_tw_buckets net/ipv4/tcp_max_tw_buckets
emit_sysctl net.ipv4.tcp_fin_timeout net/ipv4/tcp_fin_timeout
emit_sysctl net.ipv4.ip_local_port_range net/ipv4/ip_local_port_range

file_val conntrack_count "$ROOT/proc/sys/net/netfilter/nf_conntrack_count"
file_val conntrack_max "$ROOT/proc/sys/net/netfilter/nf_conntrack_max"

if command -v dmesg >/dev/null 2>&1 && out=$(dmesg 2>/dev/null); then
    n=$(printf '%s\n' "$out" | grep -c 'nf_conntrack: table full' || true)
    emit dmesg_table_full "$n"
else
    emit dmesg_table_full na
fi

if [ -r "$ROOT/proc/net/softnet_stat" ]; then
    v=$(awk '{s=$2; n=0; for(i=1;i<=length(s);i++){c=substr(s,i,1); n=n*16+index("0123456789abcdef", tolower(c))-1} d+=n} END{print d+0}' "$ROOT/proc/net/softnet_stat" 2>/dev/null) || v=''
    if [ -n "$v" ]; then emit softnet_dropped "$v"; else emit softnet_dropped na; fi
else
    emit softnet_dropped na
fi

numsum nic_rx_dropped "$ROOT/sys/class/net/*/statistics/rx_dropped"
numsum nic_tx_dropped "$ROOT/sys/class/net/*/statistics/tx_dropped"
numsum nic_rx_errors "$ROOT/sys/class/net/*/statistics/rx_errors"
numsum nic_tx_errors "$ROOT/sys/class/net/*/statistics/tx_errors"

if command -v tc >/dev/null 2>&1; then
    out=$(tc -s qdisc show 2>/dev/null) || out=''
    if [ -n "$out" ]; then
        q=$(printf '%s\n' "$out" | awk '{ for (i=1;i<NF;i++) {
            tok=$i; gsub(/[()]/,"",tok)
            if (tok=="dropped") { v=$(i+1); gsub(/[^0-9]/,"",v); if (v!="") { d+=v; found=1 } }
            if (tok=="overlimits") { v=$(i+1); gsub(/[^0-9]/,"",v); if (v!="") { o+=v; found=1 } }
          } }
          END { if (found) printf "%d %d\n", d+0, o+0; else print "na na" }' 2>/dev/null) || q='na na'
        set -- $q
        emit qdisc_dropped "${1:-na}"
        emit qdisc_overlimits "${2:-na}"
    else
        emit qdisc_dropped na
        emit qdisc_overlimits na
    fi
else
    emit qdisc_dropped na
    emit qdisc_overlimits na
fi

emit sysctl_conf_sha256 "$(sha256 "$ROOT/etc/sysctl.d/99-pingmesh-tuning.conf")"
emit modprobe_conf_sha256 "$(sha256 "$ROOT/etc/modprobe.d/nf_conntrack.conf")"
emit modules_load_conf_sha256 "$(sha256 "$ROOT/etc/modules-load.d/nf_conntrack.conf")"

if command -v systemctl >/dev/null 2>&1; then
    v=$(systemctl is-active pingmesh-agent.service 2>/dev/null) || v=''
    if [ -n "$v" ]; then emit agent_active "$v"; else emit agent_active na; fi
else
    emit agent_active na
fi
if command -v pingmesh >/dev/null 2>&1; then
    if command -v timeout >/dev/null 2>&1; then
        v=$(timeout 10 pingmesh agent version 2>/dev/null) || v=''
    else
        v=$(pingmesh agent version 2>/dev/null) || v=''
    fi
    if [ -n "$v" ]; then emit agent_version "$(printf '%s\n' "$v" | trim)"; else emit agent_version na; fi
else
    emit agent_version na
fi
file_val agent_last_export "$STATE/last-export"
if [ -r "$STATE/firewall-applied" ]; then
    set -- $(cat "$STATE/firewall-applied" 2>/dev/null || true)
    if [ -n "${1:-}" ]; then emit firewall_generation "$1"; else emit firewall_generation na; fi
    if [ -n "${2:-}" ]; then emit firewall_applied_at "$2"; else emit firewall_applied_at na; fi
else
    emit firewall_generation na
    emit firewall_applied_at na
fi
