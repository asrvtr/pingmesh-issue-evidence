# 09: Host-suspect

**What to build:**
- Agents record their Probe's health for each Window: CPU steal, load and clock offset. The Controller stores these readings.
- When a Probe's CPU steal is over a configurable threshold (default 10%) in a Window, the Probe is Host-suspect: its row and column get an icon, and its Pairs' states are unchanged.
- The Pair page shows both Probes' health readings.

**Blocked by:** 08 (Pair drill-down and lost Pings).

**Status:** resolved

- [x] Exported Windows include Probe health readings.
- [x] Scripted exports with steal over the threshold make the Matrix JSON flag that Probe's row and column. Pair states are the same as without the flag.
- [x] Below the threshold, there is no flag.
- [x] With no config override, the threshold is 10%.
- [x] The Pair page shows steal, load and clock offset for both ends.

## Answer

**Contract (`crates/export`):** `Window.health: Option<ProbeHealth>`, with `ProbeHealth { steal_pct, load1, clock_offset_ms }`, each an `Option<f64>`. Everything is `#[serde(default, skip_serializing_if = "Option::is_none")]`.
- **`FORMAT_VERSION` stays 1**, for the reason documented on the constant: the field is additive both ways. A new Controller reads old Windows as having no health. An old Controller ignores the field.
- Unit test: `probe_health_is_optional_in_both_directions`.

**Agent (`crates/agent/src/health.rs`, a `Sampler` polled from the `run` tick):**
- Once per Window, on the first tick after it ends:
  - `steal_pct`: the steal share of all CPU time between the two `/proc/stat` `cpu` readings at the Window's edges. Total = user+nice+system+idle+iowait+irq+softirq+steal; guest time is already inside user.
  - `load1`: the first field of `/proc/loadavg`.
  - `clock_offset_ms`: from `adjtimex(2)`. It is the clock's lead over its time source in ms (negative: behind), `None` while the kernel clock is unsynchronised (`TIME_ERROR` or `STA_UNSYNC`). This sandbox is unsynchronised, so the seam sees `None`.
- A reading the kernel doesn't give is left out.
- `Aggregator::set_health(start, health)` stores it, and `take_ended` puts it into the Window. The only other `run.rs` edit is the three lines that poll the sampler. The sampler keeps running while the Agent is failed closed.
- **Windows without Pings carry no health.** Health rides on Windows that exist, and the aggregator creates a Window only for a Ping. The Agent still samples, but a Window with nothing in it (no peers configured, or failed closed) is not exported just to carry health. This keeps "no Window from the source Probe = Stale" as it was.
- **Tests:**
  - Seam 1: `windows_are_minute_aligned_and_count_the_pings_sent_and_answered` now also checks that every exported Window has health that could be true: steal in 0..=100, load within 4 of the kernel's, offset finite if present. It cannot force steal. Mutation check: `health: None` in `take_ended` fails it.
  - Unit tests in `health.rs`, hand-worked from `/proc/stat` text: steal 35 of 1000 ticks is 3.5%, guest ticks not double-counted, a missing steal column gives no reading, the Window attribution. This is a deviation from "test only at the seams". The seam can't see a wrong denominator, because steal is about 0 there.

**Controller (`crates/controller/src/health.rs`):**
- **Storage:** table `probe_health (source, window_start, steal_pct, load1, clock_offset_ms)`, all readings Nullable. ReplacingMergeTree on (source, window_start), TTL 90 days, written in `collect_probe` next to the lost Pings. A Window with no health has no row. Ticket 11's retention test now requires the table and its 90-day TTL (it used to skip a missing one).
- **Config:** `thresholds.host_suspect_steal_pct`, default 10.0. It is "over", so exactly 10% is not flagged. Negative and non-finite values are rejected.
- **Matrix JSON:** `host_suspect: [{ "probe": "ams", "steal_pct": 35.0 }]`, in Matrix order. It is per Window, so past Windows show their own flags. A Probe's row and column are both flagged by that one entry. Cells are untouched.
- **Matrix HTML:** `<span class="host-suspect">` with a warning icon and the words "Host-suspect" (visually hidden in the narrow headers, visible in the legend and on the Pair page), on the Probe's row header and column header, with a tooltip stating the steal and threshold. The legend has an entry.
- **Pair page:** `PairView.health { source, destination }`, each a `ProbeHealthView { probe, host_suspect, threshold_pct, now, history, windows_over_threshold, max_steal_pct }`. The panel has one `section.health[data-role=source|destination]` per Probe with `[data-reading=steal|load|clock-offset]` and a two-hour summary. An unsynchronised clock reads "not synchronised".
- **Tests (`crates/controller/tests/host_suspect.rs`):**
  - `steal_over_the_threshold_flags_the_probe_and_leaves_every_pair_state_alone`: 35%, 3%, exactly 10% and 10.1%. The `rows` are identical to a mesh with the same Pings and no steal. HTML flags are on the row and column headers of the two flagged Probes only.
  - `a_probe_is_host_suspect_in_the_windows_where_its_steal_is_high`: per Window, and no flag without a reading.
  - `the_threshold_is_10_percent_unless_the_config_says_otherwise`: default 10, then 5 and 30 through the config file.
  - `probe_health_is_stored_once_per_window_even_when_redelivered`.
  - `the_pair_page_shows_steal_load_and_clock_offset_for_both_ends`: JSON and HTML, both directions.
  - Mutation checks: `>=` for `>` fails the 10.0 case.

**Notes for later tickets:**
- Ticket 16 (Problems: "a Host-suspect Probe") can read `Matrix.host_suspect`.
- `Controller::health_views` and `host_suspects` are the two reads.

**Rebuild marks on the Pair page (ticket 14's open criterion):**
- `PairView.rebuilds`: the Rebuilds of either Probe inside the 2 h history (`rebuild_marks` with `metros: [src, dst]`, `from` = the history start, `to` = the end of the shown Window), oldest first. The panel lists them in words ("fra Rebuilt <time> UTC", "(noticed)" for ones the Controller only observed) and every chart draws a dotted line at the time with the Metro's name.
- Test: `rebuilds_of_either_probe_are_marked_on_the_pair_page_timeline` (`tests/rebuild.rs`), covering a command Rebuild and a noticed one, both directions, Pairs of only one of the Probes, a page after the history, and the line's x position (hand-worked).
- **Bug fixed on the way:** `Controller::has_probe` looked at the hand-listed `[[probes]]` only, so the Pair page 404'd for a Probe that came from the fleet. It now uses `probes()`.

## Review remediation (2026-12-21): clock offset source

**Assumption from the Opus adversarial review (not checked on a host at the time):** under chrony,
which the fleet requires, `adjtimex(2)`'s `offset` is always about 0 because chrony turns the kernel
PLL off and disciplines the clock by frequency only. The original implementation in
`crates/agent/src/health.rs` read `-(tx.offset)`.

**Verified on one production Probe (read-only, no changes made):** `ams` (`45.77.138.160`) on
2026-12-21 around 23:18 UTC, using `pingmesh-deploy/keys/id_ed25519` over SSH. Each SSH command was
bounded with `timeout`.

- `chronyc tracking`: `System time : 0.000055390 seconds fast of NTP time`, `Leap status : Normal`,
  `RMS offset : 0.000041949 seconds`, `Root dispersion : 0.001017749 seconds` (a second sample had
  `0.000055371 s fast`, root dispersion `0.001026475 s`). `chrony` active and enabled; uptime 2 days.
- Kernel `adjtimex` (`syscall(159)` with `modes = 0`, three samples 2 s apart on x86_64): return 0,
  `status = 0x0` (`STA_UNSYNC` clear, `STA_NANO` clear), `offset = +0.000000 ms` exactly every time,
  `esterror = +0.927000 ms`, `maxerror = +89.4 ms` growing by 1 ms/s. (`adjtimex` CLI was not
  installed on the Probe.)
- So the Opus concern is **confirmed**: on a healthy chrony-synced Probe the old reading was
  `Some(-0.0)` while chrony measured +0.055 ms fast. Clock-suspect could not fire from real drift,
  and the Controller's `D` correction was always 0, so absolute one-way delays were the raw figures
  whenever the fixed `clock_error_ms` gate passed. The host's `esterror` (0.927 ms) is consistent
  with the default 2 ms combined bound, but is not exported or consumed by the existing model.

**Change:** `crates/agent/src/health.rs` now runs `chronyc tracking` without a shell (`Command`
argument `tracking`), bounded by a 2 s timeout (child killed on timeout), and parses `System time`
(seconds fast/slow of NTP time, sign preserved) gated on a synchronised `Leap status` (`Normal`,
`Insert second` or `Delete second`). Any failure, timeout, missing/unrecognised leap status, or
malformed output returns `None` rather than a made-up zero. The old `adjtimex` reading is kept only
as a fallback when `chronyc` is **not installed** (`ErrorKind::NotFound`, e.g. a host disciplined by
systemd-timesyncd); it is never used when `chronyc` exists but fails or is unsynchronised, because
under chrony its kernel offset is the untrustworthy zero above.
**No error field was added:** the export model and Controller consume only the point offset and the
configurable combined `clock_error_ms`; chrony's esterror/root dispersion remains unexported.

**Tests:** `crates/agent/src/health.rs` unit fixtures include the captured `ams` tracking output
(+0.055390 ms), slow/fast signs, leap-second status, unsynchronised/malformed/empty output, failed
command (no fallback), missing binary (fallback), and a wedged `chronyc` killed at the timeout.

**Limitations:** verified on one Probe (`ams`), not the whole fleet; other Probes are assumed to run
the same chrony setup. The SSH check was read-only and bounded; no production binary or config was
changed. `chronyc tracking` reflects chrony's estimate against its NTP sources, so asymmetric NTP
paths and chrony's own error remain bounded only by the existing configured thresholds.

## Independent review follow-up (2026-12-21)

No code change was needed or made for the chrony reading in `health.rs` during review remediation; the independent review found the main implementation sound and recorded evidence gaps to carry into live verification:

- Fleet-wide chrony was only inspected on `ams` (`45.77.138.160`); the other 32 Probes' chrony installation, enabled state and `Leap status` are unverified. If a Probe lacks `chronyc`, the `adjtimex` fallback could still yield the old unjustified kernel reading.
- The raw host transcript for `ams` was not preserved; only the summary and parser fixture remain.
- `chronyc tracking` under the shipped `ProtectSystem=strict`/`NoNewPrivileges` unit sandbox has not been run end-to-end, so whether the Agent service can reach chrony's command socket is unproven (if blocked, offsets are `None` and absolute delays are withheld).
- The 2 ms combined error bound remains an owner decision not derived from chrony's `esterror`/root dispersion.

These require read-only live-fleet checks (and a decision on the error bound), not a local code change; the live verification stage should confirm every Probe reports a synchronised `chronyc` offset rather than relying on the single `ams` sample.
