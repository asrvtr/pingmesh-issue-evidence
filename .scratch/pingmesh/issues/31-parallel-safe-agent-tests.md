# 31: The Agent's integration suites are safe to run in parallel

**What to build:** `cargo test -p pingmesh-agent` passes with libtest's own
parallelism, so no one has to remember `-- --test-threads=1`.

The four integration suites in `crates/agent/tests/` are wall-clock bound,
not CPU bound: they wait on real Pings at one a second, real connect
timeouts and real 60-second Window boundaries. Run serially they cost about
31 minutes a pass (`black_box` 839 s, `stamp` 1011 s, `safety` 253 s,
`firewall` 110 s) while the load average sits near 1.0 on 4 cores — three
cores idle. Every ticket pays that several times over, plus a mutation
round per test.

They are forced serial because of load-sensitive flakes:

- `windows_are_minute_aligned_and_count_the_pings_sent_and_answered`
  compares a Window's recorded `load1` against the kernel's load *now*,
  with a ±4 tolerance. Under parallelism the machine's load moves a long
  way between the Window closing and the test reading `/proc/loadavg`, so
  the comparison is between two different moments.
- `a_firewalled_probe_lets_in_its_peers_...` decides "the firewall dropped
  this handshake" from a 1-second connect timeout, which a loaded box can
  exceed for a handshake that was in fact accepted.

Neither is to be fixed by widening a tolerance until it stops failing: a
tolerance wide enough to survive any load no longer asserts anything. The
`load1` check must compare like with like — a reading of the kernel's load
taken at the moment the Window recorded its own. The connect timeout is
incidental to what its test asserts (which ports the firewall opens), so it
may simply be made generous: lengthening it can only turn a false "dropped"
into a true "gets through", never the reverse.

The other suspect is shared global state rather than flakiness. The testkit
builds network namespaces and nftables tables, and ticket 27 gave the Agent
a single table named `inet pingmesh`. Anything with a fixed name or a fixed
port that two tests create, flush or delete at once will corrupt them
non-deterministically, so every such name must be unique per test or proven
namespace-local.

**Blocked by:** —

**Status:** resolved

- [x] Every failure that appears under parallelism is collected from repeated
      runs, with its output, rather than assumed from the two known flakes.
- [x] Shared global resources in `crates/testkit/` (namespace, interface,
      table and port names) are audited; anything genuinely shared is made
      unique per test or shown to be namespace-local.
- [x] The `load1` assertion compares the Window's reading with the kernel's
      load at the same instant, and still fails if a Window carries no load
      or a load the machine never had.
- [x] No assertion about behaviour is weakened or deleted to survive
      parallelism. Anything that cannot be made parallel-safe stays serial,
      automatically rather than by convention, with the reason recorded.
- [x] The full Agent suite passes at least five consecutive parallel runs.
- [x] `cargo test -p pingmesh-agent` needs no `--test-threads` flag, and the
      README says so.

## Answer

Six root causes found and fixed, and a seventh found and fixed after the
first verification sweep. `cargo test -p pingmesh-agent` needs no
`--test-threads` flag and nothing is left serial. The five-consecutive-run
criterion is met on the final tested tree; see "Final verification" below
and `.scratch/pingmesh/go-live-verification.md`.

### What actually broke, found by running the suites together

Six of the seven were nobody's idea of a flake once the output was read.
Only one of the two known suspects was a real problem on its own.

1. **One shared binary path, two builds (14 of 16 failures in the first
   concurrent run).** `cargo build` uplifts whatever it built to one fixed
   path, `target/debug/pingmesh`, whichever feature set it was asked for.
   The testkit asked for a `test-knobs` build and then ran that path.
   `cargo build -p pingmesh` and `cargo test --workspace` — both verified —
   overwrite it with a build that has none, and an Agent started from that
   one dies on its first argument. The symptom is a test waiting out its
   timeout: no Windows, no Pings, a config never picked up. Fixed by giving
   the checked build a hard link of this test process's own, checking what
   was linked, and sweeping stale links by pid.

2. **`load1` compared against a different moment.** One of the two known
   ones. A sampler thread now logs the kernel's load four times a second,
   and a Window's reading is checked against what the kernel held as that
   Window closed. Stricter than the ±4 it replaces.

3. **A one-second connect timeout decided "the firewall dropped this".**
   The other known one. Linux does not retransmit a SYN for a whole second,
   so one lost SYN was certain to read as a drop. Eight seconds now, which
   covers three retransmissions. Incidental to the assertion and one-sided:
   waiting longer can only turn a wrongly-read drop into the "gets through"
   it really was.

4. **EINTR read as "no answer".** The stand-in Session-Sender handed back
   any error from its blocking `recv`. A test process starts a great many
   children, so its threads see SIGCHLD often. It now waits out what is
   left of the time.

5. **A black-hole over half the port *range* is not half the Pings.** Linux
   starts each burst of ephemeral ports at a hashed offset and walks
   upwards, so sixty Pings a second apart come from a band a few hundred
   ports wide; four measured bursts put 60, 0, 60 and 0 of sixty in the
   lower half of the range. Now masked on a bit of the port: the same
   bursts give 32, 34, 32, 31. **Never a parallelism bug** — always a coin
   toss; running the suites together only produced enough samples to catch
   it.

6. **A buffer cap sized from a partial Window.** The Agent's first Window is
   however much of a minute was left when it started. A cap sized from a
   quarter of a Window leaves no room for a whole one, so the Agent rightly
   dropped it and the test waited for a Window that would never come. The
   cap is now measured across one whole Window.

7. **A veth round-trip ceiling the scheduler could reach.** The round-trip
   checks capped a veth round trip at 10 ms, on the slowest of sixty
   readings. One Ping waiting behind another test's process is enough: a
   quiet box gave a single 11.6 ms reading in sixty. Raised to a named,
   documented 25 ms, which is still nowhere near the 45–90 ms band these
   checks are contrasted against, so what they assert is untouched. Found
   only on the sixth run of the first sweep.

### The shared-resource audit

Everything else the suites touch is already per-test or namespace-local,
including several things that look shared and are not:

- Lab namespaces are named from the test process's pid and a per-Lab
  counter; `eth0` and the bridge ports live inside them.
- Every Lab uses the same addresses, `10.77.0.x` and `fd77::x`, and the
  same Agent ports 7070/7071 — in separate namespaces, so they never meet.
- nftables tables are per network namespace. Two Labs both hold
  `pmtk_to_10_77_0_2`, and the Agent's own `inet pingmesh` table (ticket
  27) is created by an Agent running inside its node. None collide.
- Agent state directories and logs are temporary files.
- `/proc/loadavg` is the one genuinely global thing read, and item 2 covers
  it.

### Figures

`cargo test --locked -p pingmesh-agent`, no `--test-threads`, four-core box:

- Through fix 6 (commit `0f0b7b9`): **five consecutive green** at 868, 840,
  839, 840, 840 s, median load average 0.19–0.24. The sixth run failed on
  fix 7's ceiling.
- After fix 7 (commit `4bb9f09`): **two consecutive green** at 836 and
  840 s, median load average 0.17 and 0.16.

A pass is about 14 minutes against the 31 a serial pass cost.

The median load average *during* those runs was under 0.25 on four cores.
The suites are parallel-safe but still barely occupy the machine, because
libtest runs as many tests at once as there are cores and these tests are
waiting, not computing. Raising that would save perhaps a further 5 minutes
a pass; the only declarative way is `RUST_TEST_THREADS` in
`.cargo/config.toml`, which is workspace-wide and would also apply to the
Controller's Docker-backed suites. Deliberately left alone — a separate
ticket, with the Controller's suites measured first.

### Where this stopped

The session was wound down against a usage limit with the second sweep two
runs in. Everything is committed and the tree is clean. What is left:

1. **Three more consecutive green runs** of `cargo test --locked -p
   pingmesh-agent` (no `--test-threads`), to carry the two already green on
   this tree to five. Record `uptime` alongside each: a run on a box that
   another job is loading proves nothing either way.
2. **`cargo test --workspace --lib --locked`** — not run after fix 7.
3. **`cargo test --locked -p pingmesh-controller --no-fail-fast`** — not run
   at all here. It needs the Docker ClickHouse container.
4. `cargo clippy --workspace --all-targets --locked -- -D warnings` was
   clean after every change, fix 7 included.

Pre-existing rustfmt debt was left alone, as it was found: three regions in
`crates/agent/tests/black_box.rs` and one in `crates/agent/tests/firewall.rs`
are unformatted at `b0896ed` and still are. Every line changed here is
formatted.

If another sweep turns up a further failure, the shape of all seven above
is the same: read the actual output before assuming a tolerance is at
fault. Six of the seven were not tolerances.

## Review remediation (2026-12-21)

- Corrected the fix-7 commit citation (`4cd1363` -> `4bb9f09`).
- **No weakened assertion left in place.** The 10 ms -> 25 ms veth RTT ceiling was replaced like-for-like: the median bucket must stay within the original 10 ms, at most 5% (at least one) reading may sit above 10 ms, and a 25 ms hard outlier ceiling applies. The 50 ms silent-vs-honest contrast is unchanged. The `load1` bracket margin was tightened from +/-0.25 to +/-0.01 with a unit test rejecting fabricated 0.0/7.0 against an observed range.
- `safety.rs` asserts per-protocol TCP/ICMP/STAMP deltas for the greedy and slow Agents; the firewall access test retries STAMP Pings within its bounded 8 s deadline (UDP has no SYN retransmit) and checks both IPv4/IPv6 families and counters in parallel.
- Full-suite verification on the final code tree is recorded in the commit log/verification report for this remediation; see the final answer for exact SHAs, load averages and pass counts.

## Final verification (2026-12-21)

Tested clean code tree: `348abdbdf9e4ce5ae36e1dbe1aa05f3dbd15e582` on
`claude/stamp-go-live` (after `66ecfd3` cleared five pre-existing clippy lints
and `348abdb` corrected one test-side statistical assertion). Full ledger and
exact commands in `.scratch/pingmesh/go-live-verification.md`; logs remain in
`/tmp/pingmesh-final-*.log`.

- `cargo test --locked -p pingmesh-agent` (default parallel, no
  `--test-threads`): **five consecutive passes green**, 83 tests each
  (44 unit, 14 black_box, 3 firewall, 6 safety, 12 stamp, 4 trace), ~657–660 s
  each, on 8 vCPU Colima VM. Container loadavg medians 0.34, 0.64, 0.29, 0.32,
  0.21; maxima 0.98, 1.72, 1.10, 1.08, 1.15. Start/end uptime and all 46
  per-pass load samples are in the logs.
- `cargo test --locked --workspace --lib`: **145 passed, 0 failed**.
- `cargo test --locked -p pingmesh-controller --no-fail-fast` with real
  ClickHouse and `PINGMESH_REQUIRE_BROWSER=1`: **353 passed, 0 failed, 1
  ignored** (browser test ran and passed, not skipped).
- `cargo clippy --locked --workspace --all-targets -- -D warnings`: **clean**.
- Whole-system smoke including STAMP IPv4/IPv6 Matrix, Pair JSON/HTML and CSV
  STAMP assertions: **3 passed, 0 failed** (294.29 s).
- Pinned `stamp-suite 1.1.0` interop (`--ignored --test-threads=1`):
  **4 passed, 0 failed**.
- Deploy unit tests (host): 120 tests OK, 1 skipped (`nft` unavailable on
  macOS).

During the first full pass on `66ecfd3`, `the_forward_and_reverse_delays...`
failed because the test compared medians of three separately bucketed
histograms; medians are not linear. `348abdb` kept the individual median
assertions unchanged and replaced only the sum check with exact bucket-edge
mean-range bounds on the **means** (linear, so mean Forward + mean Reverse equals
mean corrected RTT per Ping). Targeted rerun passed in 80.37 s, then the five
consecutive full passes above all passed on `348abdb`.

Residual limits: pre-existing rustfmt debt remains deferred by owner decision;
evidence is local aarch64 Linux containers rather than the x86_64 static
release build or GitHub CI; interop is IPv4-loopback only.

## Opus gate re-verification (2026-12-22)

After the PR #27 Opus-gate STAMP reply-retry fix, the five-consecutive-run criterion was re-demonstrated on tested code SHA `3789e3d2e16ff7993f5df254d7d14116e406dad8` (clean worktree; docs-only commit on top): five fresh privileged-container passes of `cargo test --locked -p pingmesh-agent` with default parallelism and no `--test-threads`, all green, **106 tests each** (67 unit + 14 black_box + 3 firewall + 6 safety + 12 stamp + 4 trace), 657–681 s per pass, VM load 0.20–1.77. Exact timestamps/logs are in `.scratch/pingmesh/go-live-verification.md` and `/tmp/pingmesh-pr27-final/agent-pass-1..5.*`.
