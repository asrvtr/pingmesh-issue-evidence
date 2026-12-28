# The STAMP wire code is vendored from stamp-suite, not taken as a dependency

Relates to [ADR-0013](0013-stamp-not-twamp.md) (why STAMP) and [ADR-0002](0002-long-running-agent-pulled-over-ssh.md) (the Agent is one binary shipped over SSH).

## Context

The owner's instruction was to use an existing, actively maintained TWAMP implementation in C, Rust or Go, and not to write one from scratch. A survey of every candidate found one that is clearly ahead of the rest: [`asmie/stamp-suite`](https://github.com/asmie/stamp-suite) — Rust, MIT, STAMP RFC 8762 and 8972 with a Session-Sender and a Session-Reflector, published conformance matrices, 65 integration test files, and CI gated on live interop against Nokia's `twampy` and CUJO's reflector.

The alternatives are weaker on every axis. `twamp-rs` is v0.2.0 with one maintainer. `teaparty` is GPL-3.0 and declares `proc-macro = true`, so it cannot be a library at all. No Go project implements STAMP usably, and every Go TWAMP option is client-only or months old with no users. `perfsonar/owamp` is the reference C implementation but ships no Ubuntu package — `apt-cache` on 24.04 finds neither `owamp`, `twping` nor `twamp` — so shelling out to `twping` would mean building from source or trusting a third-party apt repository on every Probe.

The Agent, though, is a single static Rust binary with compiled-in caps, a `PingGate` every Ping passes through, a 24-hour fail-closed watchdog and an nftables table it owns. Those invariants decide how `stamp-suite` can be used.

## Decision

**Vendor the protocol core into `crates/stamp/`; do not depend on the crate and do not run its binary.**

- Four files, about 1,127 lines, copied with their MIT notice and the upstream commit (`b609e5b`) recorded: `packets.rs` (the wire structs, with compile-time assertions that the fields tile the packet, and the lenient parsing RFC 8762 §4.6 needs for undersized TWAMP-Light replies), `time.rs` (NTP and PTP timestamps, with the 68-year era unfolding), `error_estimate.rs` and `clock_format.rs`, plus the ~30-line reply assembler from `receiver/assemble.rs`. None of them depends on anything outside the set once the TLV and `clap` imports are stripped.
- Upstream's hex interop vectors (`tests/fixtures/interop/`) come with it as golden tests.
- The Agent writes its own Session-Sender and Session-Reflector tasks — roughly 120 lines — on sockets it already owns.
- Its own crate, not a module inside the Agent, so the boundary is obvious and nobody hand-edits vendored code.

## Considered options

- **Depend on the crate with an exact pin.** The most literal reading of "use an existing implementation". It brings 18 mandatory dependencies into an Agent that has about 15, among them `clap`, `tracing-subscriber` and `toml` — and `clap` is not confined to the binary, it is woven through `configuration.rs`, `stats.rs` and `clock_format.rs`. Every protocol module is `#[doc(hidden)]` behind "may change in any 1.x release", and the author means it: 1.1.0's own changelog lists library-API breakage, and `master` is already moving TLV codepoints. Decisively, its run loops own their sockets, their scheduling, a stdout-duplicating writer thread and process-wide signal handlers, so they could not be put behind `PingGate` — we would end up calling only the byte-level functions anyway, having paid for all of it.
- **Spawn the binary.** Ruled out on data, before any architectural objection. `--output-format json` emits no per-probe record at all, only aggregate summaries; the per-probe line behind `-R` is an unstructured stderr string carrying T2 and T3 but **not T1, T4 or the reflector's sequence number** — exactly the three values the one-way delay and loss-direction work needs. On top of that: one role per process, the target list needs a restart to change, and every packet would bypass `PingGate` and the fail-closed watchdog.
- **Write the codec from the RFC.** Rejected by the owner's instruction, and rightly: the byte layouts, the era unfolding and the lenient short-packet handling are the parts that are easy to get wrong and expensive to debug in a fleet.

## Consequences

- **What is borrowed is the risky part; what is written is the part that must be ours.** Scheduling and socket ownership have to live in the Agent for the compiled-in caps, the rate gate and the watchdog to apply to STAMP Pings the way they apply to the other three protocols.
- **It is a fork, and it will drift.** `crates/stamp/` carries upstream's commit and is re-diffed deliberately, not tracked. The golden interop vectors are what catch a divergence that matters.
- **The real `stamp-suite` binary stays useful as an independent interop peer** in CI, validating the vendored codec against a separate RFC 8762 implementation without being linked into anything we ship.
- **If RFC 8972 TLVs are ever needed** — the Class of Service TLV is how STAMP carries DSCP — this decision inverts. The TLV module is 7,721 lines, far too much to maintain as a fork, and taking the crate with an exact pin becomes the lesser evil. Reopen this ADR before adding per-DSCP measurement, not after.
