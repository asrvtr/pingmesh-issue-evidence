# 06: Agent safety: caps, fail-closed, bounded buffer

**What to build:** The Agent can't harm the network or its own Probe, whatever config or Controllers do.
- **Compiled-in caps:** at least 1 s between Pings per Pair per protocol, payload at most 1500 B, at most 1,000 Pings/s in total. Config can lower these limits, never raise them.
- **Fail-closed:** after 24 h with no `export` call, the Agent stops sending Pings but keeps answering them. It resumes on the next `export`. Test builds may shorten this timeout; production builds can't change it.
- **Bounded buffer:** the local buffer has a size cap and drops the oldest Windows first.
- **systemd unit:** the Agent ships with a unit that caps CPU and memory.

**Blocked by:** 01 (Tracer bullet).

**Status:** resolved

- [x] Config asking for more than a cap is clamped to the cap, and the clamp is logged.
- [x] With no `export` past the timeout, the Agent stops sending but peers' Pings to it are still answered. The next `export` resumes sending.
- [x] Filling the buffer past its cap drops the oldest Windows, and disk use stays within the cap.
- [x] The systemd unit sets CPU and memory caps.

## Answer

All four criteria are covered by `crates/agent/tests/safety.rs` (Agent black-box seam). The two slow tests in it each wait about two minutes for real Windows. They run in parallel with `black_box.rs`.

**What was built (`crates/agent`):**
- `caps.rs`: the compiled-in caps and `Effective::within_caps`. The caps are at least 1 s between Pings per Pair per protocol, at most 1500 B of payload, at most 1000 Pings/s in total, and at most 1 GiB of buffer. A config value beyond a cap is clamped to it, with one log line per clamp.
- `gate.rs`: `PingGate::may_send()` is the one check every Pinger makes before each Ping, whatever its protocol. It refuses while the Agent has failed closed. It also enforces the total rate, TCP and ICMP together, with a token bucket that holds one second's worth of Pings plus one. Refused Pings are neither sent nor counted, and their number is logged once a minute. Every Pinger (TCP and ICMP share `send_pings` in `run.rs`) schedules each Pair and protocol `gate.ping_interval()` apart.
- `watchdog.rs`: fail-closed after 24 h (`FAIL_CLOSED_AFTER`) with no `export`. The listener keeps answering. The time of the last export is kept in `<state-dir>/last-export`. The first `run` on a fresh state dir starts the clock, so restarting the Agent doesn't reset it. Each `export` call records the time, and a running Agent resumes within about 0.5 s.
- `buffer.rs`: before writing a Window, the oldest stored Windows are dropped until the new one fits, so disk use (the apparent size of the Window files) never goes over the cap. Lowering the cap in config trims the buffer at once. `export` skips Windows that are dropped while it reads.
- `pingmesh-agent.service`, printed by `pingmesh agent systemd-unit`, sets `CPUQuota=25%`, `MemoryHigh=192M`, `MemoryMax=256M`, `TasksMax=64` and `LimitNOFILE=4096`. It also sets `StateDirectory=pingmesh-agent` and runs `/usr/local/bin/pingmesh agent run --state-dir /var/lib/pingmesh-agent` as root.

**Contract change (`crates/export`):** `AgentConfig` has a new field, `limits: Limits`. Every field of `Limits` is optional: `ping_interval_ms`, `max_payload_bytes`, `max_pings_per_sec` and `max_buffer_bytes`. The field is `#[serde(default)]`, so configs without it still parse. `Window` is unchanged, so `FORMAT_VERSION` was not bumped.

**Test-only knob:** the cargo feature `test-knobs` (on `pingmesh-agent`, forwarded by `pingmesh`) adds `run --test-fail-closed-after-secs N`. That value is min'd with 24 h, both in the CLI and in `Watchdog::new`, so it can only shorten the timeout. A build without the feature rejects the flag. testkit's `pingmesh_binary()` now builds with `--features test-knobs`. The buffer cap needs no knob, because config can lower it.

**Testkit additions:** `Agent::start_with(node, RunOptions { fail_closed_after })`, `Agent::log()` (the run process's stderr, also printed when a test panics), `Agent::buffer_disk_use()`, `Node::tcp_connect(addr, timeout)` and `Node::count_icmp_echo_requests_from(src)` (an nftables counter of ICMP Pings arriving).

After the merge with ticket 04, the safety tests count TCP and ICMP together for the caps. The fail-closed test checks that ICMP Pings stop and resume too.

**Notes for later tickets:**
- Any new Pinger, such as Payload Pings, must call `gate.may_send()` before each Ping and schedule `gate.ping_interval()` apart. Payload Pings must also stay within `Effective::max_payload_bytes`. No Payload Pinger exists yet, so the payload cap is only clamped and logged so far.
- The Primary's install step (ticket 10 or 15) can install the unit with `pingmesh agent systemd-unit > /etc/systemd/system/pingmesh-agent.service`. `export` writes `last-export` into the state dir, so the SSH user must be able to write there. With the unit as shipped, that user is root.
- `export --since ''` loads every buffered Window into memory. With a 1 GiB buffer, a Controller's first pull after a long outage could be large. Paging may be needed later.

