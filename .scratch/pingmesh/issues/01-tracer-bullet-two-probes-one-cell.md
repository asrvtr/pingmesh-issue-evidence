# 01: Tracer bullet: two Probes, one Matrix cell

**What to build:** The thinnest complete path through the system.
- **Agents:** two Agents on IPv4 send TCP Pings to each other once per second. Every Ping uses a new source port, timed SYN→SYN-ACK against the peer Agent's listener.
- **Windows:** each Agent summarises its Pings into one-minute Windows aligned to the wall clock: Pings sent, Pings answered, and an RTT histogram with fixed log-scale buckets.
- **Agent commands:** `apply-config` sets the peer list. `export --since <cursor>` streams finished Windows plus a new cursor.
- **Controller:** pulls each Agent through an Agent-transport interface: real SSH in production, a scripted fake in tests. It writes Windows to ClickHouse and serves the Matrix as JSON and as server-rendered HTML.
- **Matrix:** rows are source Probes, columns are destination Probes, each cell shows p50 RTT and Healthy or Unreachable.

Also builds the test scaffolding that later tickets extend:
- **Agent seam:** real Agent binaries in Linux network namespaces, with tc/netem to impair traffic, driven only through their command line and the network.
- **Controller seam:** a fake Agent transport, a controllable clock and a real ClickHouse container. Results are checked through the Matrix JSON.
- **End-to-end smoke test:** Agents in network namespaces, a Controller over real SSH to localhost.

The HTML is in the Vultr theme from the start: white text on dark blue, and a header with the VULTR wordmark (all caps), or the official logo if one is configured, next to "Pingmesh". The visual reference is the Matrix view (A) of the UI prototype on branch `prototype/pingmesh-ui-concepts`.

Single Rust binary with `agent` and `controller` subcommands. Both share the Window export type, which carries a format version from day one.

**Blocked by:** None (can start immediately).

**Status:** resolved

- [x] Two Agents in network namespaces produce minute-aligned Windows. Their counts and histograms match the Pings actually sent and answered.
- [x] Every TCP Ping uses a different source port.
- [x] Calling `export` twice with the same cursor returns the same Windows.
- [x] With a fake transport serving scripted exports, the Controller stores Windows in ClickHouse, and the Matrix JSON shows p50 and Healthy for answered Pairs.
- [x] A Pair whose Pings all go unanswered shows as Unreachable.
- [x] The HTML Matrix renders the same model as the JSON.
- [x] The HTML uses the Vultr theme: white on dark blue, VULTR wordmark in caps, or the logo when one is configured.
- [x] Smoke test: Agents in network namespaces, the Controller pulls them over real SSH, and the Matrix shows the expected states. When netem blocks one Pair, that Pair shows as Unreachable.
- [x] Tests check only behaviour visible at the seams.

## Answer

Done on branch `claude/ticket-01-tracer-bullet`. Running `cargo test --workspace` runs 32 tests and takes about 4 minutes: the Agent black-box tests and the smoke test each wait for a real minute Window.

- **Agent seam:** `crates/agent/tests/black_box.rs`, built on `crates/testkit` (network-namespace Lab, nftables `Impairment::Block`, throwaway sshd, ClickHouse container).
- **Controller seam:** `crates/controller/tests/` (fake transport, manual clock, real ClickHouse).
- **End-to-end smoke test:** `crates/pingmesh/tests/smoke.rs` runs three Agents and the real Controller over SSH. The blocked ams→fra Pair shows as Unreachable in both the JSON and the HTML.

Notes for later tickets:
- The dev sandbox kernel has no netem, so impairment is nftables drops for now. Delay and loss impairments (ticket 03 onward) need a kernel with netem, or another mechanism behind `Impairment`.
- **Cursor:** the start of the last exported Window, in Unix seconds. `""` means from the beginning. The SSH transport sends `--since ''` for a Probe that has never been pulled.
- The smoke test covers only the pull path. Config push and Agent upgrade over SSH belong to tickets 10 and 15.
- If the wall clock steps backwards, a Window could start before a cursor already handed out and never be exported. This isn't handled yet.
