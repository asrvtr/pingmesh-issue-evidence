#!/bin/sh
# pingmesh-probe-tuning: idempotent kernel tuning for Pingmesh Probes.
#
# New Probes run this from cloud-init; deploy/install-probe-tuning runs the same
# file on Probes that already exist. It writes the persistent files below and
# applies them to the running kernel, so a reboot keeps the same values. Safe to
# repeat.
#
#   /etc/sysctl.d/99-pingmesh-tuning.conf   conntrack table size, conntrack
#                                           timeouts and TCP/backlog headroom
#   /etc/modprobe.d/nf_conntrack.conf       conntrack hashsize at module load
#   /etc/modules-load.d/nf_conntrack.conf   load nf_conntrack in sysinit before
#                                           systemd-sysctl applies net.netfilter.*
#
# Usage: pingmesh-probe-tuning [--check]
#   --check   verify the running values without writing anything; exit non-zero
#             on any mismatch
#
# PINGMESH_ROOT prefixes filesystem paths (for tests); leave unset on a Probe.
set -eu

ROOT=${PINGMESH_ROOT:-}
SYSCTL_CONF=$ROOT/etc/sysctl.d/99-pingmesh-tuning.conf
MODPROBE_CONF=$ROOT/etc/modprobe.d/nf_conntrack.conf
MODULES_CONF=$ROOT/etc/modules-load.d/nf_conntrack.conf
HASHSIZE_FILE=$ROOT/sys/module/nf_conntrack/parameters/hashsize
HASHSIZE=32768

if [ "$(id -u)" -ne 0 ]; then
    echo "pingmesh-probe-tuning: must run as root" >&2
    exit 1
fi

expected_sysctl() {
    cat <<'EOF'
# Pingmesh Probe kernel tuning. Written by pingmesh-probe-tuning; local edits are overwritten.
#
# The stock nf_conntrack_max of 7680 filled up under a diagnostic burst and the
# kernel dropped packets ("nf_conntrack: table full"); 65536 entries over 32768
# buckets with shorter timeouts leaves headroom and ages idle flows out.
net.netfilter.nf_conntrack_max = 65536
net.netfilter.nf_conntrack_buckets = 32768
net.netfilter.nf_conntrack_tcp_timeout_established = 300
net.netfilter.nf_conntrack_tcp_timeout_time_wait = 30
net.netfilter.nf_conntrack_tcp_timeout_fin_wait = 30
net.netfilter.nf_conntrack_tcp_timeout_close = 5
net.netfilter.nf_conntrack_tcp_timeout_syn_sent = 30
net.netfilter.nf_conntrack_tcp_timeout_syn_recv = 30
net.netfilter.nf_conntrack_tcp_timeout_last_ack = 15
net.netfilter.nf_conntrack_udp_timeout = 15
net.netfilter.nf_conntrack_icmp_timeout = 15
net.netfilter.nf_conntrack_generic_timeout = 120
#
# TCP/backlog/port headroom for a Probe measuring every peer in the Mesh.
net.ipv4.tcp_max_syn_backlog = 4096
net.core.netdev_max_backlog = 4096
net.ipv4.tcp_max_tw_buckets = 65536
net.ipv4.tcp_fin_timeout = 15
net.ipv4.ip_local_port_range = 10240 65535
EOF
}

expected_modprobe() {
    cat <<'EOF'
# Pingmesh Probe conntrack hash table size, applied when nf_conntrack loads.
options nf_conntrack hashsize=32768
EOF
}

expected_modules_load() {
    cat <<'EOF'
# Pingmesh Probe: load nf_conntrack in sysinit so systemd-sysctl can apply
# the net.netfilter.* settings in /etc/sysctl.d/99-pingmesh-tuning.conf.
nf_conntrack
EOF
}

apply() {
    install -d -m 755 "$ROOT/etc/sysctl.d" "$ROOT/etc/modprobe.d" "$ROOT/etc/modules-load.d"

    expected_sysctl > "$SYSCTL_CONF"
    expected_modprobe > "$MODPROBE_CONF"
    expected_modules_load > "$MODULES_CONF"

    # Make sure the module is loaded: modprobe.d above sets the hashsize if this
    # is the first load, and an already-loaded module is resized below.
    modprobe nf_conntrack 2>/dev/null || true
    if [ -w "$HASHSIZE_FILE" ]; then
        printf '%s\n' "$HASHSIZE" > "$HASHSIZE_FILE" ||
            echo "pingmesh-probe-tuning: could not resize $HASHSIZE_FILE" >&2
    elif [ -e "$HASHSIZE_FILE" ]; then
        echo "pingmesh-probe-tuning: $HASHSIZE_FILE is not writable; hashsize applies on reboot" >&2
    fi

    sysctl --system
}

check_file() {
    got=$(cat "$1" 2>/dev/null || true)
    if [ "$got" != "$2" ]; then
        echo "pingmesh-probe-tuning: $1 differs from the expected file" >&2
        fail=1
    fi
}

verify() {
    fail=0
    while IFS= read -r line; do
        case "$line" in ''|'#'*) continue ;; esac
        key=$(printf '%s' "${line%%=*}" | tr -d '[:space:]')
        want=$(printf '%s' "${line#*=}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
        got=$(sysctl -n "$key" 2>/dev/null | tr '\t' ' ' | sed 's/^[[:space:]]*//;s/[[:space:]]*$//') || got=''
        if [ "$got" != "$want" ]; then
            echo "pingmesh-probe-tuning: $key is '$got', expected '$want'" >&2
            fail=1
        fi
    done <<EOF
$(expected_sysctl)
EOF

    if [ -e "$HASHSIZE_FILE" ]; then
        got=$(tr -d '[:space:]' < "$HASHSIZE_FILE")
        if [ "$got" != "$HASHSIZE" ]; then
            echo "pingmesh-probe-tuning: nf_conntrack hashsize is '$got', expected '$HASHSIZE'" >&2
            fail=1
        fi
    fi
    check_file "$SYSCTL_CONF" "$(expected_sysctl)"
    check_file "$MODPROBE_CONF" "$(expected_modprobe)"
    check_file "$MODULES_CONF" "$(expected_modules_load)"
    return "$fail"
}

case "${1:-}" in
    --check)
        verify
        ;;
    "")
        apply
        verify
        ;;
    *)
        echo "usage: pingmesh-probe-tuning [--check]" >&2
        exit 2
        ;;
esac
