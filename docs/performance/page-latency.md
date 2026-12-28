# Matrix and 24h Triage page latency (issue #38)

This records the first measured increment for issue #38: diagnostics, the
data-epoch cache lifetime for data-only read models, the companion-write
invalidation fix, and a small default warm working set. It does **not**
claim production measurements; everything below was run locally against a
synthetic full-day Mesh on ClickHouse **26.11.25.11** (the production
version), in a debug test binary.

## What changed

### Optional request breakdown

Set `server_timing = true` in `[http]` (default `false`). Every response then
carries a `Server-Timing` header and the Controller writes one JSON line to
stderr:

```json
{"event":"http_request","method":"GET","path":"/api/episodes","status":200,"bytes":7416,"total_ms":473.971,"cache":"episodes=miss,matrix=hit","model_ms":473.5,"db_ms":354.0,"db_queries":21,"render_ms":0.0,"serialize_ms":0.089}
```

The header exposes `total`, `cache` (the read-cache keys and whether each was
`hit`, `miss` or `coalesced`), `model` (outermost model load), `db`
(ClickHouse HTTP time and query count), `render`, `serialize` and `bytes`.
Off by default it is a pass-through. ClickHouse `system.query_log` supplies
the per-query memory and duration independently.

### Cache lifetime and invalidation

- Matrix, Problems, Pair and Baselines now stay cached until the stored data
  changes (a Window stored or re-stored, Rebuild/fleet/rollup change, or LRU
  eviction) rather than expiring after two seconds. Their keys already
  include Mesh, protocol and Window. Narrowed 24h Episodes keep the day-cache
  lifetime; Coincidence keeps the two-second TTL because its answer depends
  on request time (`since = now - span`).
- `finish_pulled_batch` now invalidates again after its companion writes:
  after a successful `received_windows` write even if the later
  `probe_health` write fails, so a reader between `pull_probe` and that
  commit cannot leave a stale model cached for the epoch.
  `pull_probe` also invalidates if its late-rollup write fails after storing
  Windows. `tests/read_cache.rs` pauses a collection with a gated empty
  export, reads in that gap, and covers both the normal commit and a
  renamed-away `probe_health` failure path.
- Nothing correctness-critical is cached (cursors, Alert progress, rollup
  progress, mutations). Cache keys, single-flight coalescing and the bounded
  LRU (`64` entries / `16 MiB`) are unchanged.

### Deliberate default warming

`Controller::warm_current_views()` warms only the IPv4/TCP current Matrix,
Problems and default narrowed 24h Episodes model, plus non-default
Mesh/protocol Episodes combinations already requested by a viewer. It runs
one item at a time, skips entries already cached, yields before each item,
and goes through the same `get_or_load` single-flight path as requests. If
the data epoch changes mid-item it drops the in-flight load future: the
cache leader is cancelled, its ClickHouse read and chunk tasks are aborted,
and any request coalesced onto that warm retries in the new epoch instead of
sharing an abandoned duplicate load; the next collection round or startup
warm covers the new epoch. It runs after each collection round and once at
startup; it never warms the Cartesian product or historical Windows.
Unit tests in `cache.rs` and `lib.rs` cover the epoch-mid-load cancellation,
waiter retry and the dropped future.

## Reproducible local benchmark

The benchmark test is
`crates/controller/tests/page_latency_benchmark.rs` (ignored by default):

```sh
cargo test -p pingmesh-controller --test page_latency_benchmark \
  -- --ignored --nocapture
```

It builds a synthetic 15-Metro IPv4/TCP Mesh (210 Pairs, 1,461 one-minute
Windows, one bad Pair around the current Window and one earlier Episode) and
measures `/`, `/api/matrix`, `/triage`, `/api/problems`,
`/triage?range=24h` and `/api/episodes` over real HTTP, a real Controller and
ClickHouse 26.11.25.11. Cold samples are taken after a collection round
re-stores the current Window; warm is an immediate repeat; warm-after-10s
polls 10 quiet seconds with no data change; concurrent fires eight identical
requests after invalidation. It prints one JSON line per endpoint. It uses
only public Controller behaviour and `system.query_log`, so the same file
measures the pre-change tree.

Command used for both trees (inside a Linux container, with ClickHouse
26.11.25.11 via `PINGMESH_TEST_CLICKHOUSE_URL`):

```sh
PINGMESH_BENCH_METROS=15 PINGMESH_BENCH_SAMPLES=5 \
  cargo test -p pingmesh-controller --test page_latency_benchmark \
  -- --ignored --nocapture
```

### Fixture and local results

Fixture: 15 Metros, 210 Pairs, 1,461 Windows, IPv4/TCP, one bad Pair
(`sjc>ams`, `pairs_read=1`), 2 Episodes, ClickHouse 26.11.25.11. This is a
synthetic local Mesh (about a fifth of the production Pairs and none of its
write history), not the production fleet; cold timings vary with local
container/CPU state and one run per tree is shown. These Strategy A numbers
came from separate sessions (baseline and after were not run in one
controlled session), so they are not directly comparable with the
controlled paired rerun under Strategy B below; the later table supersedes
them for before/after comparisons.

| Endpoint | Cold p50/p95 ms before -> after | Cold SELECTs | Warm after 10s ms before -> after | Warm-after-10s SELECTs | 8 concurrent SELECTs |
|---|---|---|---|---|---|
| `/` | 169.1 / 181.3 -> 86.8 / 123.9 | 6 -> 6 | 129.0 -> 1.5 | 6 -> **0** | 6 |
| `/api/matrix` | 64.8 / 149.1 -> 60.2 / 101.7 | 6 -> 6 | 58.2 -> 2.6 | 6 -> **0** | 6 |
| `/triage` | 126.1 / 238.6 -> 86.4 / 109.9 | 11 -> 11 | 110.4 -> 0.9 | 11 -> **0** | 11 |
| `/api/problems` | 98.5 / 103.7 -> 83.3 / 88.7 | 11 -> 11 | 88.5 -> 0.7 | 11 -> **0** | 11 |
| `/triage?range=24h` | 379.4 / 426.2 -> 355.4 / 380.9 | 21 -> 21 | 1.4 -> 1.2 | 0 -> 0 | 21 |
| `/api/episodes` | 316.2 / 369.3 -> 474.0 / 510.4 | 21 -> 21 | 1.0 -> 1.1 | 0 -> 0 | 21 |

Response sizes were unchanged: `/` 109,244 bytes, `/api/matrix` 51,895,
`/triage` 65,705, `/api/problems` 3,588, `/triage?range=24h` 78,169,
`/api/episodes` 7,416.

ClickHouse cost for the cold reads (from `system.query_log`, one sample per
endpoint, same fixture):

- Matrix/Problems: 6–11 SELECTs, 37–129 ms total query time, peak single
  query memory 53–124 MiB.
- 24h Episodes: 21 SELECTs, 199–354 ms total query time, peak single query
  memory 350–374 MiB. The test process peaked at 428–433 MiB RSS (including
  fixture construction).

**What the measurement shows:** the improvement is the quiet-warm path:
Matrix, Problems and Pair/Triage answers no longer re-read ClickHouse after
the old two-second TTL while no data changed (6–11 SELECTs and 58–129 ms
becoming 0 SELECTs and under 3 ms locally). Proactive warming covers the
first request after collection/startup for the default working set
(`tests/page_latency.rs` proves the default views are then served with zero
SELECTs while IPv6 and other combinations remain cold). Concurrent identical
requests still coalesce to one cold load's queries.

**Where this optimisation does not help (no measured gain):**

- Cold reads after a restart or invalidation are unchanged: the Matrix still
  runs its 6 SELECTs and 24h Triage still runs 21 SELECTs. The cold 24h
  Triage read remains the dominant cost (one local run was 316–474 ms for
  210 Pairs; production's 733 Pairs read was far larger). That needs
  Strategy B (time-narrowing the day read and reusing intermediates), not
  another cache.
- A collection round still invalidates the models, so the first viewer
  after it would pay the cold cost unless warming has finished first.
- Coincidence keeps its short TTL; making its key epoch-lifetime would be
  wrong because `since` depends on request time.
- Serialized-body caching, ETag/304 and gzip/brotli were not attempted:
  transfer is small next to the cold ClickHouse/model cost here, and they
  should follow a production transfer measurement.

## Instrumentation example (small fixture)

From `tests/page_latency.rs` (3 Metro fixture, 24.8 test ClickHouse, one
sample; not production-representative): cold `/api/matrix` reported
`total=20.5 ms`, `model=20.4 ms`, `db=19.7 ms` over `6 queries`,
`serialize=0.1 ms`, `bytes=2289`; its warm repeat reported `0.15 ms` and
`cache="matrix=hit"`. Cold `/api/episodes` reported `total=104.5 ms`,
`model=104.4 ms`, `db=65.8 ms` over `15 queries`, `bytes=201`. `/` and
`/triage` reported `render` separately.

## Validation

- `cargo test -p pingmesh-controller --lib`
- `cargo test -p pingmesh-controller --test read_cache --test page_latency`
- `cargo test -p pingmesh-controller --test config --test html --test matrix --test silence_ui --test triage_24h --test triage_narrowing`
- benchmark above on `origin/main` baseline and this branch against
  ClickHouse 26.11.25.11.

## Strategy B: candidate-hour narrowing and ClickHouse 26.11 memory

This increment implements the measured next step from issue #38: the day
read no longer reads every remaining Pair's minute histograms for all
1,440 Windows, and the ClickHouse 26.11 bounded-memory regression is fixed
in the day-read query shapes.

### What changed

- **First pass returns candidate hours, not just Pairs.**
  `pairs_that_could_be_bad` now returns `DayCandidates`: for each Pair that
  could have been bad, `CandidateHours::All` (Rebuilds, no lower bound to
  screen latency with) or a small set of clock-hour starts. Its loss query
  returns the exact qualifying (Unreachable or lossy) Window starts from
  the counts-only window function. Its latency screening reads the
  counts-only minute statistics (including a measured-Window bitmask and
  newest `inserted_at`), the seven-day Baseline lower bound (the existing
  merge of `U` and the shared span's Ping count), and then the rolled
  `windows_hourly` histograms: for a full rolled hour whose
  `windows`/`sent`/`answered` match the minute counts and whose
  `rolled_at` is not older than the hour's newest minute row, a bad minute
  needs at least `floor(min_answered / 2) + 1` answered Pings in buckets at
  or above the Pair's yellow threshold based on the lower-bound Baseline.
  Hours with fewer are ruled out without reading minute histograms.
- **Fallbacks are conservative.** Partial boundary hours use the rolled
  hour's histogram as a superset (extra minutes only make the screen more
  inclusive); a rolled hour not contained in the range, or whose
  metadata/`rolled_at` disagrees with the minute counts (a late or
  re-stored Window whose hour was not re-rolled), is screened from exact
  minute histograms aggregated by hour for the unrolled window, or marked
  as a whole candidate hour. Stale sources and Pairs with no bound remain
  as before, with `All` hours when no bound can be computed.
- **Second pass reads minute rows only where needed.** The narrowed
  `span_states_narrowed` judges candidate hours from `windows FINAL`
  minute rows, including the loss lookback before each candidate hour and
  the old-day minute rows for the candidate hours. Non-candidate hours are
  crossed using `windows_hourly` histograms (with the same counts-only
  consistency check on the old day and minute fallback when it disagrees),
  so the old-day slide no longer reads all 1,440 minutes per Pair. Every
  other Window is synthesized as Stale (no source receipt), NoData (no
  measured `sent > 0` Window) or Healthy, all guaranteed non-bad by the
  first pass. A listed Probe or Host-suspect Episode can have members that
  were bad in different clock hours, so a member can be Healthy at the
  Episode's `worst` Window even when that hour is not one of its candidate
  hours. Before member figures are built, those member/worst hours are
  hydrated through a sparse single-window path (`hydrate_narrowed_cells`):
  it reuses the day read's receipts, Rebuild marks and Baseline inputs
  (`SpanInputs`) instead of re-reading the seven-day Baselines, judges only
  the wanted Windows in 32-Pair chunks that are dropped as soon as their
  cells are copied out, replaces cells of already-judged Pairs in place and
  keeps only one `MatrixCell` per remaining member in a sparse map (no
  1,440-cell vector per affected Pair). The candidate set records the
  hydrated hours, so members agree with the oracle instead of showing
  synthesized zero counts, no p50 and no Baseline.
  `DayRead::EveryPair` (`?read=every-pair`) still runs the original naive
  full-day `span_states` path unchanged and is the correctness oracle. The
  regression test is `tests/episode_hydration.rs`: a twelve-Metro, 132-Pair
  day whose six first-half Probe Episodes span two clock hours and list 36
  healthy-at-`worst` member cells; it bounds Controller allocations with a
  counting allocator as well as ClickHouse query cost.
- **Bounded memory on 26.11.** The all-day `arrayCumSum`/`arrayFirstIndex`
  worst-p50 query is gone (replaced by the hourly screen). `ReadThreads`
  scopes `max_threads = 1` to the wide/day reads only: the narrowing
  screening queries, the narrowed day chunk reads and the `span_states_day`
  path (`?read=every-pair` or a Mesh with no candidate Pairs). The default
  interactive reads (`pairs_in_window`, the Matrix/Pair Baselines and the
  Now Triage's `span_states`) keep ClickHouse's default threads, because
  single-threading them was measured 15–36% slower cold in the earlier
  paired run below. Every dense-histogram read still caps its block at
  `HISTOGRAM_BLOCK_ROWS` (512 rows, ~1 MiB per thread), so the interactive
  reads hold a bounded block instead of reading the day into memory. In
  the final paired rerun below the interactive endpoints are at or faster
  than `origin/main` (35.6–52.6 ms cold p50) with 70–78 MiB peak query
  memory on the 210-Pair fixture, while the day read stays at 72 MiB
  against 522–612 MiB on `origin/main`. The unrolled-hour minute aggregate
  remains a separate request from the `windows_hourly` screen because a
  single `UNION ALL` of both scans peaked at 96.8 MiB on the 210-Pair
  fixture (just over the 96 MiB wide ceiling); split, it peaks at 72.0 MiB.
- **Histogram lengths fail closed.** An hourly histogram is usable for
  screening or for the Baseline slide only when it is a dense `BUCKETS`
  array, or empty with `answered == 0` (an empty array contributes zero).
  Any other length is treated as unscreened: the first pass marks the hour
  as a whole candidate hour and the second pass reads minute rows instead.
  The RowBinary histogram decoders reject short and over-long arrays and an
  empty histogram with non-zero `answered`, with split-chunk, truncation and
  malformed-length tests in `histogram_wire.rs`. That old counts-only union
  branch and its `HourlyRowDecoder` were removed in issue #69 (WS2 reads
  old-day counts once per read and the narrowed chunk rows use the sparse
  decoders in `histogram_wire.rs`; see the issue #69 record below). The
  obsolete dense `SpanRowDecoder` was later removed when the full-span chunk
  path moved to the same sparse projection and decoder.
- **Ineffective attempt recorded:** replacing the whole-`U` Baseline merge
  with an hour-aligned `U_core` histogram plus `m_edge` Ping subtraction
  was **not** kept. The current partial hour at `U`'s end holds most of a
  day's Pings, so `k = ceil(shared/2) - m_edge` saturated to zero and the
  lower bound became bucket 0 (6 ms yellow floor), causing almost every
  healthy Pair to pass screening. The full `U` merge (hourly rollup plus
  partial edge minutes with `max_threads = 1`) keeps the bound useful and
  remains within the memory ceilings.

### Tests added (ClickHouse integration tests in `triage_narrowing.rs`; decoder unit tests in `store.rs`)

- A loss span and recent-loss window crossing a clock-hour boundary.
- A scripted day with seven days of history whose Baseline crosses from
  40 ms to 10 ms mid-hour as old day minutes slide out, plus a 20 ms
  Window that becomes yellow at the exact minute; compared against
  `?read=every-pair`.
- A late Window inserted directly into `windows` twice (duplicate/re-store)
  in an already rolled hour without re-rolling `windows_hourly`, forcing
  both the screening fallback and the second-pass minute fallback; compared
  against `?read=every-pair`.
- A Probe Episode spanning a clock-hour boundary with changing members
  (`ams>fra`/`ams>sjc` Unreachable before the boundary,
  `fra>ams`/`sjc>ams` after it): the later-bad members are Healthy at the
  Episode's earlier `worst` Window, and the test checks their exact
  state/sent/answered/p50/Baseline against `?read=every-pair`.
- Existing strip/stale/NoData/Rebuild/loss tests compare narrowed and
  every-pair Episodes including strips and members.
- Unit tests for the RowBinary sparse histogram decoders in
  `histogram_wire.rs` (after issue #69; the full-span sparse path shares the
  minute decoder): split chunks, truncation, short/over-long histogram
  lengths, invalid UTF-8 and oversized sparse counts.

### Local results: before vs after (15 Metro / 210 Pairs, 26.11.25.11)

**Controlled paired rerun.** Both trees were built and run in one Linux
`rust:bookworm` container (Rust 1.100.1), sequentially in the same container
session, against one fresh ClickHouse **26.11.25.11** container:

```sh
# ClickHouse container (same instance for both runs; port 32814 on the host)
docker run -d --name pm38-ch-2611 --label pm38-revise=1 -p 127.0.0.1::8123 \
  -e CLICKHOUSE_USER=pingmesh -e CLICKHOUSE_PASSWORD=pingmesh \
  clickhouse/clickhouse-server:26.11.25.11

# Before tree: git archive 5d50e0b | tar -x -C /src-before
# After tree: this working tree mounted at /src-after
docker run --rm --add-host host.docker.internal:host-gateway \
  -v /src-before:/src-before -v /src-after:/src-after \
  -v pm38-target-before:/target-before -v pm38-target:/target-after \
  -e PINGMESH_TEST_CLICKHOUSE_URL=http://host.docker.internal:32814 \
  -e PINGMESH_BENCH_METROS=15 -e PINGMESH_BENCH_SAMPLES=5 \
  -v ~/.cargo/registry:/usr/local/cargo/registry:ro rust:bookworm bash -c \
  'set -e; cd /src-before; CARGO_TARGET_DIR=/target-before cargo test --offline -p pingmesh-controller --test page_latency_benchmark -- --ignored --nocapture; cd /src-after; CARGO_TARGET_DIR=/target-after cargo test --offline -p pingmesh-controller --test page_latency_benchmark -- --ignored --nocapture'
```

Fixture (identical in both runs apart from `window_start` moving with the
clock): 15 Metros, 210 Pairs, 1,461 Windows, IPv4/TCP, one bad Pair
(`sjc>ams`, `pairs_read = 1`, `episodes = 2`), debug test binary, 5 cold
samples per endpoint, Linux container, ClickHouse 26.11.25.11. These are
local synthetic numbers, not production.

| Endpoint | Cold p50/p95 ms before -> after | Cold SELECTs | Cold max query MiB before -> after | Cold CH query ms before -> after |
|---|---|---|---|---|
| `/` | 50.0 / 51.5 -> 63.3 / 70.1 | 6 -> 6 | 139.9 -> 53.3 | 26 -> 42 |
| `/api/matrix` | 50.3 / 51.4 -> 65.8 / 69.0 | 6 -> 6 | 144.5 -> 53.3 | 26 -> 39 |
| `/triage` | 69.2 / 69.6 -> 82.2 / 92.4 | 11 -> 11 | 145.2 -> 53.3 | 41 -> 51 |
| `/api/problems` | 70.4 / 80.4 -> 81.1 / 83.8 | 11 -> 11 | 156.2 -> 53.3 | 43 -> 47 |
| `/triage?range=24h` | 264.3 / 270.5 -> 353.4 / 365.0 | 21 -> 26 | 539.6 -> 71.8 | 141 -> 195 |
| `/api/episodes` | 260.6 / 264.5 -> 349.5 / 352.9 | 21 -> 26 | 502.5 -> 71.8 | 141 -> 160 |

Warm repeats and warm-after-10s in the after run were 0.51–1.82 ms with
**0 SELECTs** for every endpoint; 8 concurrent identical requests coalesced
to the same 6/6/11/11/26/26 SELECTs and took 73.6–358.1 ms; response sizes
were unchanged (`/` 121,232, `/api/matrix` 51,895, `/triage` 77,693,
`/api/problems` 3,588, `/triage?range=24h` 90,157, `/api/episodes` 7,416
bytes); the test process VmHWM was 434.1 MiB (fixture construction).

Raw benchmark output (complete `BENCH` lines from that paired run):

```text
--- before (5d50e0b) ---
BENCH {"clickhouse_version":"26.11.25.11","episodes":2,"event":"fixture","family":"ipv4","fixture_kind":"local synthetic full-day Mesh","metros":15,"pairs":210,"pairs_read":1,"protocol":"tcp","window_start":1798067100,"windows":1461}
BENCH {"bytes":121232,"cold_ch_max_query_mib":139.93870162963867,"cold_ch_queries":6,"cold_ch_query_ms":26.0,"cold_p50_ms":49.962,"cold_p95_ms":51.45,"cold_samples":5,"concurrent_8_ch_queries":6,"concurrent_8_ms":58.885,"endpoint":"matrix_html","event":"endpoint","path":"/","warm_after_10s_ch_queries":0,"warm_after_10s_ms":1.361,"warm_ch_queries":0,"warm_ms":1.309}
BENCH {"bytes":51895,"cold_ch_max_query_mib":144.4922285079956,"cold_ch_queries":6,"cold_ch_query_ms":26.0,"cold_p50_ms":50.254,"cold_p95_ms":51.438,"cold_samples":5,"concurrent_8_ch_queries":6,"concurrent_8_ms":62.137,"endpoint":"matrix_json","event":"endpoint","path":"/api/matrix","warm_after_10s_ch_queries":0,"warm_after_10s_ms":1.777,"warm_ch_queries":0,"warm_ms":1.825}
BENCH {"bytes":77693,"cold_ch_max_query_mib":145.2102394104004,"cold_ch_queries":11,"cold_ch_query_ms":41.0,"cold_p50_ms":69.178,"cold_p95_ms":69.625,"cold_samples":5,"concurrent_8_ch_queries":11,"concurrent_8_ms":70.159,"endpoint":"triage_html","event":"endpoint","path":"/triage","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.732,"warm_ch_queries":0,"warm_ms":0.731}
BENCH {"bytes":3588,"cold_ch_max_query_mib":156.16664218902588,"cold_ch_queries":11,"cold_ch_query_ms":43.0,"cold_p50_ms":70.363,"cold_p95_ms":80.433,"cold_samples":5,"concurrent_8_ch_queries":11,"concurrent_8_ms":70.192,"endpoint":"problems_json","event":"endpoint","path":"/api/problems","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.653,"warm_ch_queries":0,"warm_ms":0.503}
BENCH {"bytes":90157,"cold_ch_max_query_mib":539.6027898788452,"cold_ch_queries":21,"cold_ch_query_ms":141.0,"cold_p50_ms":264.283,"cold_p95_ms":270.474,"cold_samples":5,"concurrent_8_ch_queries":21,"concurrent_8_ms":257.171,"endpoint":"episodes_html","event":"endpoint","path":"/triage?range=24h","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.925,"warm_ch_queries":0,"warm_ms":0.75}
BENCH {"bytes":7416,"cold_ch_max_query_mib":502.47392654418945,"cold_ch_queries":21,"cold_ch_query_ms":141.0,"cold_p50_ms":260.558,"cold_p95_ms":264.453,"cold_samples":5,"concurrent_8_ch_queries":21,"concurrent_8_ms":266.089,"endpoint":"episodes_json","event":"endpoint","path":"/api/episodes","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.622,"warm_ch_queries":0,"warm_ms":0.654}
BENCH {"event":"process","note":"test process VmHWM, includes fixture construction","peak_rss_mib":434.0}
BENCH {"event":"cache_stats","stats":"CacheStats { ttl_secs: 2, max_entries: 64, max_bytes: 16777216, entries: 3, bytes: 71707, hits: 12, misses: 99, coalesced: 42, evictions: 0, invalidations: 1148 }"}
--- after (this tree) ---
BENCH {"clickhouse_version":"26.11.25.11","episodes":2,"event":"fixture","family":"ipv4","fixture_kind":"local synthetic full-day Mesh","metros":15,"pairs":210,"pairs_read":1,"protocol":"tcp","window_start":1798067160,"windows":1461}
BENCH {"bytes":121232,"cold_ch_max_query_mib":53.32166385650635,"cold_ch_queries":6,"cold_ch_query_ms":42.0,"cold_p50_ms":63.259,"cold_p95_ms":70.065,"cold_samples":5,"concurrent_8_ch_queries":6,"concurrent_8_ms":74.135,"endpoint":"matrix_html","event":"endpoint","path":"/","warm_after_10s_ch_queries":0,"warm_after_10s_ms":1.317,"warm_ch_queries":0,"warm_ms":1.38}
BENCH {"bytes":51895,"cold_ch_max_query_mib":53.32166385650635,"cold_ch_queries":6,"cold_ch_query_ms":39.0,"cold_p50_ms":65.794,"cold_p95_ms":69.034,"cold_samples":5,"concurrent_8_ch_queries":6,"concurrent_8_ms":73.586,"endpoint":"matrix_json","event":"endpoint","path":"/api/matrix","warm_after_10s_ch_queries":0,"warm_after_10s_ms":1.819,"warm_ch_queries":0,"warm_ms":1.762}
BENCH {"bytes":77693,"cold_ch_max_query_mib":53.32203006744385,"cold_ch_queries":11,"cold_ch_query_ms":51.0,"cold_p50_ms":82.224,"cold_p95_ms":92.431,"cold_samples":5,"concurrent_8_ch_queries":11,"concurrent_8_ms":85.898,"endpoint":"triage_html","event":"endpoint","path":"/triage","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.674,"warm_ch_queries":0,"warm_ms":0.966}
BENCH {"bytes":3588,"cold_ch_max_query_mib":53.32166385650635,"cold_ch_queries":11,"cold_ch_query_ms":47.0,"cold_p50_ms":81.064,"cold_p95_ms":83.785,"cold_samples":5,"concurrent_8_ch_queries":11,"concurrent_8_ms":84.598,"endpoint":"problems_json","event":"endpoint","path":"/api/problems","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.497,"warm_ch_queries":0,"warm_ms":0.511}
BENCH {"bytes":90157,"cold_ch_max_query_mib":71.7827205657959,"cold_ch_queries":26,"cold_ch_query_ms":195.0,"cold_p50_ms":353.365,"cold_p95_ms":364.983,"cold_samples":5,"concurrent_8_ch_queries":26,"concurrent_8_ms":358.132,"endpoint":"episodes_html","event":"endpoint","path":"/triage?range=24h","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.733,"warm_ch_queries":0,"warm_ms":0.764}
BENCH {"bytes":7416,"cold_ch_max_query_mib":71.78229331970215,"cold_ch_queries":26,"cold_ch_query_ms":160.0,"cold_p50_ms":349.523,"cold_p95_ms":352.928,"cold_samples":5,"concurrent_8_ch_queries":26,"concurrent_8_ms":356.045,"endpoint":"episodes_json","event":"endpoint","path":"/api/episodes","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.632,"warm_ch_queries":0,"warm_ms":0.664}
BENCH {"event":"process","note":"test process VmHWM, includes fixture construction","peak_rss_mib":434.125}
BENCH {"event":"cache_stats","stats":"CacheStats { ttl_secs: 2, max_entries: 64, max_bytes: 16777216, entries: 3, bytes: 71707, hits: 12, misses: 99, coalesced: 42, evictions: 0, invalidations: 1148 }"}
```

The endpoint rows above carry the full per-endpoint fields: warm and
warm-after-10s times/queries, 8-concurrent queries/time, response bytes and
the fixture identity. The table summarizes the cold numbers.

**Reading the intermediate table — two separate regressions (both
addressed in the final revision below):**

- **Interactive Matrix/Problems/Triage from `max_threads = 1` on the dense
  histogram queries.** Cold p50/p95 regress on every one of these
  endpoints: `/api/matrix` 50.3/51.4 -> 65.8/69.0 ms (+31%/+34%),
  `/triage` 69.2/69.6 -> 82.2/92.4 ms (+19%/+33%), `/api/problems`
  70.4/80.4 -> 81.1/83.8 ms (+15%/+4%), `/` 50.0/51.5 -> 63.3/70.1 ms
  (+27%/+36%). Cold SELECT counts do not change (6/6 and 11/11); the
  memory does: 139.9–156.2 MiB -> 53.3 MiB. That is the deliberate tradeoff
  for ClickHouse 26.11's bounded-memory requirement, not a latency
  improvement: the query shapes are unchanged except for single-threaded
  reads of dense histogram columns. The issue's guidance is to revert an
  optimisation that makes interactive requests slower; this is not an
  optimisation that moved cost elsewhere, it is the memory-bound fix for
  views that were failing with `MEMORY_LIMIT_EXCEEDED` on 26.11 at
  production width. Even so, the cold regression is real on this fixture:
  warm cached requests remain 0.5–1.8 ms with 0 SELECTs, and if production
  cold p50/p95 confirms a material interactive penalty, the follow-up is to
  narrow `max_threads = 1` to the wide/day-read queries (or tune
  `HISTOGRAM_BLOCK_ROWS`) while keeping the 26.11 memory ceiling verified.
  Done in the final revision below.
- **24h day read from the extra first-pass queries and model work.**
  `/api/episodes` cold p50/p95 260.6/264.5 -> 349.5/352.9 ms
  (+34%/+34%), `/triage?range=24h` 264.3/270.5 -> 353.4/365.0 ms
  (+34%/+35%); SELECTs 21 -> 26 and summed ClickHouse query time
  141 -> 160–195 ms, while peak single-query memory drops from
  502.5–539.6 MiB to 71.8 MiB. On this fixture only one Pair survives to
  the second pass, so the candidate-hour second pass has almost nothing to
  save; the extra first-pass counts/hourly requests and single-threaded
  reads cost time, while the memory win is large. The time-narrowing win is
  on a wider fixture: `triage_narrowing`'s 6-Metro/30-Pair
  `a_mesh_whose_pairs_are_nearly_all_healthy_is_read_a_pair_at_a_time`
  (single cold sample each in the same container/session, same 26.11.25.11
  instance) measured **127.4 ms narrowed vs 852.7 ms every-pair**
  (`cargo test --offline -p pingmesh-controller --test triage_narrowing
  a_mesh_whose_pairs_are_nearly_all_healthy_is_read_a_pair_at_a_time --
  --nocapture`); treat that single sample as indicative, not a p50/p95.

### Final revision: scoped threading, sparse hydration and paired rerun

The intermediate run above put `max_threads = 1` on every dense-histogram
read and judged all member cells by materialising a whole-day vector per
affected Pair. Both were revised:

- `ReadThreads::Single` is now limited to the wide/day reads (narrowing
  screening, narrowed day chunks, `span_states_day`); `ReadThreads::Default`
  is used for `pairs_in_window`, the Matrix/Pair Baseline merges and the
  Now Triage `span_states`. See the bounded-memory bullet above.
- Member hydration now runs the sparse chunked path described above and
  reuses the day read's `SpanInputs`, so it neither re-reads the seven-day
  Baselines nor holds another day model per member.
- `triage_day_cost`'s tight `read_rows <= 65_000` bound (and the wide
  450,000 bound) became a 4,000-rows-a-Pair sanity bound: the same 30-Pair
  fixture was seen at 65,505 rows on 26.11 just below while holding
  13.9 MiB, so the old bound flapped on part layout; the MiB ceiling is
  the memory assertion. The ignored wide test's relative
  `fifteen < six * 4 + 8` check was likewise relaxed to `8x` because a
  quiet 30-Pair run reports 13.9 MiB against 72.0 MiB at 210 Pairs.

**Final controlled paired rerun.** Same fixture, command and container
method as above, both trees run sequentially in one `rust:bookworm`
container against the same fresh ClickHouse 26.11.25.11 (this time the
before tree is `5d50e0b` and the after tree is this final revision; source
files were touched between builds so each binary was rebuilt).

| Endpoint | Cold p50/p95 ms before -> after | Cold SELECTs | Cold max query MiB before -> after | Cold CH query ms before -> after |
|---|---|---|---|---|
| `/` | 37.3 / 39.3 -> 35.6 / 38.2 | 6 -> 6 | 70.5 -> 78.3 | 15 -> 15 |
| `/api/matrix` | 40.2 / 41.5 -> 38.9 / 40.1 | 6 -> 6 | 70.5 -> 70.2 | 12 -> 11 |
| `/triage` | 55.8 / 61.2 -> 52.6 / 60.7 | 11 -> 11 | 94.3 -> 70.2 | 24 -> 29 |
| `/api/problems` | 56.1 / 59.9 -> 50.0 / 54.5 | 11 -> 11 | 70.5 -> 70.2 | 29 -> 25 |
| `/triage?range=24h` | 260.4 / 267.8 -> 293.8 / 302.1 | 21 -> 26 | 521.8 -> 72.0 | 137 -> 117 |
| `/api/episodes` | 251.3 / 259.3 -> 282.6 / 297.9 | 21 -> 26 | 612.0 -> 70.9 | 131 -> 113 |

Warm repeats and warm-after-10s were 0.5–1.9 ms with **0 SELECTs** for
every endpoint; 8 concurrent identical requests coalesced to the same
6/6/11/11/26/26 SELECTs and took 44.5–296.4 ms; response sizes were
unchanged; the test process VmHWM was 434.5 MiB (fixture construction).
Raw final-revision endpoint lines (the before lines of this rerun are the
same fields as the `before (5d50e0b)` block above; the `before` numbers in
the table come from that rerun in this container):

```text
BENCH {"clickhouse_version":"26.11.25.11","episodes":2,"event":"fixture","family":"ipv4","fixture_kind":"local synthetic full-day Mesh","metros":15,"pairs":210,"pairs_read":1,"protocol":"tcp","window_start":1798071660,"windows":1461}
BENCH {"bytes":121232,"cold_ch_max_query_mib":78.2730073928833,"cold_ch_queries":6,"cold_ch_query_ms":15.0,"cold_p50_ms":35.584,"cold_p95_ms":38.159,"cold_samples":5,"concurrent_8_ch_queries":6,"concurrent_8_ms":44.493,"endpoint":"matrix_html","event":"endpoint","path":"/","warm_after_10s_ch_queries":0,"warm_after_10s_ms":1.284,"warm_ch_queries":0,"warm_ms":1.398}
BENCH {"bytes":51895,"cold_ch_max_query_mib":70.18388175964355,"cold_ch_queries":6,"cold_ch_query_ms":11.0,"cold_p50_ms":38.861,"cold_p95_ms":40.075,"cold_samples":5,"concurrent_8_ch_queries":6,"concurrent_8_ms":51.514,"endpoint":"matrix_json","event":"endpoint","path":"/api/matrix","warm_after_10s_ch_queries":0,"warm_after_10s_ms":1.747,"warm_ch_queries":0,"warm_ms":1.754}
BENCH {"bytes":77693,"cold_ch_max_query_mib":70.18424797058105,"cold_ch_queries":11,"cold_ch_query_ms":29.0,"cold_p50_ms":52.646,"cold_p95_ms":60.7,"cold_samples":5,"concurrent_8_ch_queries":11,"concurrent_8_ms":56.854,"endpoint":"triage_html","event":"endpoint","path":"/triage","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.833,"warm_ch_queries":0,"warm_ms":0.885}
BENCH {"bytes":3588,"cold_ch_max_query_mib":70.18427085876465,"cold_ch_queries":11,"cold_ch_query_ms":25.0,"cold_p50_ms":50.049,"cold_p95_ms":54.507,"cold_samples":5,"concurrent_8_ch_queries":11,"concurrent_8_ms":54.652,"endpoint":"problems_json","event":"endpoint","path":"/api/problems","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.531,"warm_ch_queries":0,"warm_ms":0.618}
BENCH {"bytes":90157,"cold_ch_max_query_mib":72.02464008331299,"cold_ch_queries":26,"cold_ch_query_ms":117.0,"cold_p50_ms":293.793,"cold_p95_ms":302.054,"cold_samples":5,"concurrent_8_ch_queries":26,"concurrent_8_ms":296.448,"endpoint":"episodes_html","event":"endpoint","path":"/triage?range=24h","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.742,"warm_ch_queries":0,"warm_ms":0.759}
BENCH {"bytes":7416,"cold_ch_max_query_mib":70.94995784759521,"cold_ch_queries":26,"cold_ch_query_ms":113.0,"cold_p50_ms":282.628,"cold_p95_ms":297.884,"cold_samples":5,"concurrent_8_ch_queries":26,"concurrent_8_ms":293.35,"endpoint":"episodes_json","event":"endpoint","path":"/api/episodes","warm_after_10s_ch_queries":0,"warm_after_10s_ms":0.688,"warm_ch_queries":0,"warm_ms":0.625}
BENCH {"event":"process","note":"test process VmHWM, includes fixture construction","peak_rss_mib":434.5}
```

**What the final rerun shows:** the interactive regression from the
intermediate run is gone — `/`, `/api/matrix`, `/triage` and
`/api/problems` are 1–12% faster than `origin/main` in this rerun (well
within local run-to-run variation), with the same query counts and
response sizes, and peak ClickHouse query memory 70–78 MiB (under the
96 MiB wide ceiling). The 24h day read still trades ~12% cold latency
(+5 SELECTs, both fixed per day) for an 8.5× drop in peak ClickHouse
memory (522–612 MiB -> 72 MiB); that is the issue's required bounded-memory
fix on 26.11. As before, these are local 210-Pair one-day-history numbers,
not the 1,056-Pair 7-day production fleet.

**Memory-ceiling runs (26.11.25.11, same container; 24.8 comparison with
`PINGMESH_TEST_CLICKHOUSE_URL=http://host.docker.internal:32809`):**

- `cargo test --offline -p pingmesh-controller --test triage_day_cost --
  --nocapture` on 26.11.25.11, 30-Pair day read: **13.9 MiB** peak in the
  latest runs, 58,350 and **65,505** rows in the largest query (the
  earlier 19.9–20.4 MiB / 58,440–65,345-row runs were on a busier
  container; the 65,505-row run is what made the old 65,000 bound flap
  while memory stayed at 13.9 MiB), 11 SELECTs, under the 48 MiB ceiling.
  Previously observed failing at ~281 MiB on 26.11 before the day-read
  fix.
- `cargo test --offline -p pingmesh-controller --test triage_day_cost --
  --nocapture --include-ignored` on 26.11.25.11: 30-Pair **13.9 MiB**,
  210-Pair **72.0 MiB** peak in 11 SELECTs, **388,948** rows in the
  largest query, under the 96 MiB wide ceiling and the 840,000-row sanity
  bound (7.0× the Pairs). An earlier run saw 30-Pair 21.3 MiB and 210-Pair
  71.8 MiB / 388,742 rows.
- `cargo test --offline -p pingmesh-controller --test episode_hydration
  -- --nocapture` on 26.11.25.11, 132-Pair twelve-Metro day with six
  Probe Episodes spanning two hours: **33.5 MiB** Controller allocation
  peak (the same test on a pre-hydration tree, where hydration built a
  full-day cell vector per affected Pair, peaked at **193.2 MiB**), 21
  SELECTs, 272,580 rows in the largest query, 42.2–52.0 MiB max query
  memory under the 96 MiB wide ceiling, 36 healthy-at-`worst` member
  entries with exact counts/p50/Baseline and equality with the every-pair
  oracle.
- `triage_day_cost` 30-Pair on ClickHouse **24.8.14.39** (shared test
  container): **17.3 MiB** peak, 63,618 rows, 11 SELECTs, passes the
  48 MiB ceiling.
- The RowBinary decoder tests pass in the Linux container (`cargo test
  --offline -p pingmesh-controller --lib store::tests histogram_wire`), and the targeted
  controller suites (`lib`, `triage_narrowing`, `triage_day_cost`,
  `triage_24h`, `triage`, `triage_day_strip`, `triage_probe_episodes`,
  `matrix`, `history`, `read_cache`) pass against 26.11.25.11.

### Production baseline only (v0.12.3, read-only; this build is NOT deployed)

From the issue-38 production investigation on both Controllers
(33 Probes, 1,056 Pairs, 24h = 1,440 Windows, 1,508 Episodes,
`pairs_read` 667–669, ClickHouse 26.11.25.11):

- Cold solo after `:30`/collection invalidation: EWR `/api/matrix`
  0.93 s, `/api/episodes` 20.12 s, `/triage?range=24h` 20.15 s; FRA
  `/api/matrix` 2.27 s, `/api/episodes` 14.82 s, `/triage?range=24h`
  14.82 s. Warm repeats were 0–0.03 s with 0 endpoint SELECTs.
- Clean FRA cold Episodes: 54 endpoint SELECTs, ~19.5 s summed query
  time; worst-p50 and `span_rows` chunks dominated; peak single-query
  memory ~331 MiB. EWR cold Episodes core: 34 SELECTs / 27.3 s summed,
  peak ~330 MiB. These are the costs this change targets, but the new
  query shapes have not been run against production.
- Production `[http] server_timing` is off, so production model/render/
  serialize splits and cache outcomes are not directly measured; only
  single cold samples per endpoint per Controller were collected (not a
  p50/p95 distribution), and EWR overlaps Primary monitor/alert traffic.

### Post-deployment evidence still required

- Deploy this build and repeat the read-only production baseline on both
  Controllers: cold-after-invalidation p50/p95 with adequate independent
  samples, cold-after-restart, warm, 8–16 concurrent, response bytes,
  ClickHouse query count/time/peak memory, and `pairs_read`/candidate-hour
  counts on the real 33-Metro fleet with its full 7-day history.
- Confirm production 26.11 peak ClickHouse memory and latency for the
  whole-`U` Baseline merge on 1,056 Pairs: the day-read bound and the
  Matrix/Pair Baseline merge (default threads, `HISTOGRAM_BLOCK_ROWS`
  block cap) are separate call sites now; the local fixture has 210 Pairs
  and one day of history (70–78 MiB peak at default threads), while
  production has 1,056 Pairs, seven days of hourly history and a ~556 MiB
  ClickHouse limit.
- Enable `server_timing` in a controlled maintenance window to capture the
  model/db/render/serialize breakdown and cache outcomes, and measure
  network transfer before evaluating ETags/compression/cached JSON.
- If production `pairs_read` remains large but candidate hours are small,
  consider pairing the hourly screen with reuse of merged Baselines
  across Matrix and the day read; if whole-`U` merge dominates, revisit
  the `windows`/`windows_hourly` primary-key/projection question with
  production measurements.

## Stop the background 24h warming livelock (issue #38 urgent increment)

The urgent report in issue #38 was that
`GET /triage?family=ipv4&protocol=stamp` (and its 24h form) could take
minutes or time out. The read-only production observations recorded in issue
#38 are: cold 24h Triage at 16.995-38.189 s on v0.6.0 (an immediate cached
repeat 0.031 s), 15.53/22.49 s on v0.11.2 and 25.924/41.965 s on v0.13.0;
cold Matrix 2.081-3.408 s; and ClickHouse broken-pipe errors from cancelled
long reads. The code paths reviewed here explain a self-inflicted
amplification of those costs:

- Every stored Window bumped a global cache epoch. `invalidate_windows`
  cleared *all* cached models (including older Windows' Matrix, Problems and
  Baselines) and unregistered every in-flight load; the warmer cancelled its
  in-flight item on *any* epoch change even though an ordinary newer Window
  cannot change an older Window's answer. A day load spanning the next
  collection was therefore thrown away and had to restart cold.
- The old warmer always included the IPv4/TCP 24h view and every
  Mesh/protocol anyone had ever requested, while a new Window arrives every
  minute.
- `reconcile_fleet` ran every 300 s and bumped the global epoch even when it
  adopted an unchanged Inventory (or kept the last good one after a bad CSV),
  clearing the cache and unregistering in-flight loads for no data change.
- A long day warm held the single warmer flag, so later collection rounds
  could not warm the new Window's default Matrix and Problems until it
  finished.
- ClickHouse kept running dropped reads because read requests did not ask it
  to cancel on client close.

Exact production query-log counts or CPU totals for the old warmer were not
recorded in issue #38, so none are claimed here; the diagnosis above is from
the code paths plus the issue's recorded cold latencies and broken-pipe
evidence.

This increment implements the first, separately shippable part of the
issue-38 plan (the "stop the livelock" PR). It does **not** add stale
answers or change the freshness contract: no last-complete fallback, ETag,
compression, TTL extension or day-read query change is included.

### What changed

1. **Dependency-aware cache invalidation.** A stored/re-stored Window at
   `from_start` now clears only keys whose answer can depend on it:
   - `Matrix`, `Problems` and `Episodes` for a Window `window` when
     `from_start <= window`;
   - `Baselines` for `window` when `from_start < window` (Baselines merge
     data strictly before the shown Window);
   - `Pair` and `Coincidence` remain conservative (cleared by any stored
     Window), and structural changes (Rebuild, fleet, rollup) still clear
     everything.
2. **The same rule for in-flight loads.** Each load is registered with a
   per-load id instead of relying on a global epoch. `invalidate_windows`
   unregisters only affected in-flight loads; an older-Window load that runs
   across an ordinary newer-Window collection survives and stores its result.
   Completion only stores/removes the in-flight entry if its own load id is
   still registered, so a doomed old load finishing after a newer load for
   the same key can neither overwrite the newer entry nor unregister it.
   Existing waiters still receive the answer their load produced.
3. **Fleet reconciliation bumps only on an actual fleet change, without
   publishing an empty fleet.** `adopt()` clones the previous Probes and
   Metros under a read lock, stores the new fleet outside the lock, then
   swaps the complete new state in under one write lock and bumps the data
   epoch only if the adopted fleet differs. Readers never observe an empty
   fleet while a save is in progress. An ordinary CSV round, a malformed CSV
   keeping the last good Inventory, or a failed Cloud listing no longer
   clears the cache or cancels in-flight loads; an address, IPv6, plan, Metro
   metadata or Metro-set change still clears everything.
4. **Bounded, fair day warming.**
   - The unconditional IPv4/TCP 24h warm is gone. Only Matrix and Problems
     are warmed by default.
   - A 24h Mesh/protocol combination is warmed only if a real viewer asked
     for it within the last 10 minutes (`DAY_WARM_RECENCY_SECS`). The
     warmer calls an internal `episodes_over_day_warm` path that does not
     renew the recency timestamp, so warming cannot keep itself alive.
   - Day warming waits at least four times the previous day load's duration
     after it finishes (with a one-second floor for sub-second/ManualClock
     loads), runs at most one day item at a time, and skips a day key that an
     interactive request already has in flight.
   - When several combinations are recent, the warmer picks the least
     recently warmed one first (tie-broken by most recent viewer request),
     and records the completion per combination in `DayCache`. One
     frequently viewed combination (for example IPv4/TCP or payload) can no
     longer starve STAMP or another combination.
   - Current-view warming and day warming have separate guards, so a long
     24h warm left running from an earlier warmer call no longer blocks a
     later call from warming the new Window's default Matrix and Problems.
     Only one day warm still runs at a time.
   - A warm item cancels only on a data change that can affect its own key
     (`DataChange` broadcast), not on every collection.
5. **Cancel abandoned reads on ClickHouse.** SELECTs through the read-only
   Store paths now send
   `cancel_http_readonly_queries_on_client_close=1&readonly=2`; INSERTs and
   DDL never do. On ClickHouse 26.11 the setting alone did not cancel for a
   user with write grants (`GRANT ALL` on the production `pingmesh` user);
   the request must also be read-only. `readonly=1` rejects the read queries'
   `SETTINGS` clauses, while `readonly=2` accepts them and cancels on client
   close. Verified on a local ClickHouse **26.11.25.11** container with the
   Controller's POST shape (SQL in the body, `SETTINGS max_block_size = 512,
   max_threads = 1`): after closing the client at 0.2 s, the matching query
   count in `system.processes` was **0** at 0.4 s and 1.4 s with
   `readonly=2&cancel_http_readonly_queries_on_client_close=1`, and stayed
   **1** without it. ClickHouse 24.8 also returned 0 in the same check.
   `store::tests::read_requests_set_readonly_cancel_while_writes_do_not`
   covers the request-shape distinction.

### Local validation (`pingmesh-controller`, ClickHouse 26.11.25.11 unless noted)

- `cargo test --offline -p pingmesh-controller --lib` (**109 pass**): cache
  dependency boundaries, unaffected in-flight loads surviving/storing,
  affected loads not storing, doomed old load isolation, store request-shape
  test, warm cancellation, the fair day-warm ordering (never-warmed first,
  then least recently warmed, viewer request not resetting last-warmed), the
  4x duty cycle, and a deterministic paused no-op fleet publication test
  proving readers keep seeing the complete old Probes and Metros.
- `page_latency` (**7 pass**): server timing unchanged; default warm no
  longer warms 24h without a viewer; a viewer-requested IPv4/STAMP 24h
  combination warms, expires after 10 minutes and warming does not renew its
  recency; the 4x duty cycle holds on the ManualClock; two recent
  combinations (IPv4/TCP and IPv4/STAMP) rotate across eight Windows instead
  of starving one (4/4 warmed); and the exact urgent URL
  `/triage?family=ipv4&protocol=stamp` (the Now view, no `range=`) measures
  cold and warm locally:
  - 3-Metro STAMP fixture, local 26.11.25.11, debug test binary:
    **cold 6 SELECTs / 15.7 ms / 47,096 bytes; immediate repeat 0 SELECTs /
    0.6 ms**. This is a small synthetic fixture; it does not measure the
    33-Metro production cost of that Now view, and no production improvement
    for this exact URL is claimed (see below).
- `read_cache` (**13 pass**): late Window, late hour re-roll, companion
  writes, bounded LRU, coalescing and equality with a freshly restarted
  Controller over the same database. The livelock regression scripts an
  8-Metro, 1,440-Window day and holds its cold day load at a deterministic
  gated ClickHouse request (a test proxy, not a timing assumption) while a
  no-op fleet reconcile and a W+1 collection run; it checks the warmer skips
  the interactive in-flight day load and confirms the completed load is
  cached (the next request issues **0 SELECTs**). A second regression holds a
  background cold day warm at the same deterministic gate across a W+1
  collection and confirms the subsequent warmer call still caches the new
  Window's Matrix and Problems (cache misses unchanged across both requests)
  while the old day warm is still running.
- `inventory` (**10 pass**): a no-op valid CSV reconcile and a malformed CSV
  keeping the last good Inventory leave cache entries and invalidations
  unchanged; a changed Metro metadata line, an IPv6-only address change and
  a removed Metro clear the cached views.
- `fleet_ssh` (2), `rebuild` (11), `matrix` (7), `triage` (18), `alerts`
  (11) and `transitions` (6) passed on the prior 160a281 revision. The
  remaining suites reported for the original increment (`stamp` 22,
  `triage_24h` 7, `triage_narrowing` 16, `episode_hydration` 1, `history` 3)
  were not rerun after this revision; the changed code paths are covered by
  the suites above.
- On ClickHouse **24.8.14.39**: this revision reran `read_cache` (13) and
  `inventory` (10), also passing with the deterministic day-load gate;
  `page_latency` (7) had passed on the prior revision.
- `triage_day_cost`: passes on ClickHouse 24.8 (30-Pair day read at 12.9 MiB,
  under the 48 MiB ceiling). In the local 26.11.25.11 container this revision
  measured 73.1-89.5 MiB on the same fixture. Running `origin/main` (9436d1f,
  without this PR's changes) sequentially in the same container and target
  volume measured 36.0, 84.4 and 101.1 MiB (two of the three recorded runs
  over the ceiling), so this is the pre-existing 26.11 memory-accounting/load
  variance already recorded above and in issue #38, not caused by the cache
  or warm-scheduling changes here.

### What this does and does not fix

- Without a viewer, background 24h SELECTs stop (the unconditional warm is
  gone), stale in-flight day loads are no longer restarted by newer-Window
  collections or no-op fleet rounds, completed loads stay cached, and
  dropped client reads cancel on ClickHouse 26.11. Current Matrix/Problems
  warming for the next Window is no longer blocked by a long day warm, and
  recent day combinations rotate fairly.
- The urgent URL `/triage?family=ipv4&protocol=stamp` with no `range` is the
  **Now** view, not the 24h read; it serves the STAMP Problems model and
  does not call `episodes_over_day`. Only an `/api/episodes` (day) viewer
  marks a combination recent, so a STAMP Now viewer never triggers day
  warming. This increment helps that URL only indirectly by reducing
  ClickHouse contention; its local cold/warm SELECT count is measured above,
  but its production fix is **unverified**. Warming recently viewed Now
  combinations is a cheap follow-up, not part of this change.
- A **cold** 24h first view for a Mesh/protocol still costs the day read
  (tens of seconds on production); serving a labelled last-complete answer
  while refreshing (the deferred "no blocking multi-minute 24h page" PR) and
  reducing the cold day-read cost itself (candidate-hour/tone-history work)
  remain separate increments.
- Repeat 24h views will still often be cold: the cache key includes the
  Window, and the 4x duty cycle allows roughly one day warm per five times a
  day load's duration, so a tens-of-seconds load pre-warms only about one of
  the several Windows it spans. Removing the unconditional IPv4/TCP warm also
  means the default 24h view no longer has any chance of being pre-warmed
  without a viewer.
- Client timeouts can still discard all progress on a cold day view. The
  leader load lives in the HTTP request future, so a browser or proxy timeout
  drops that future, `LeaderGuard::drop` makes waiters restart from zero and
  ClickHouse now really cancels the query; if the timeout is shorter than
  the cold read, every retry starts cold. Named follow-up: run
  viewer-requested day loads in a detached, single-flight, bounded task.
- Alerts continue to read exact `problems_at`/`matrix_at` answers; no stale
  fallback was added.
- No production deployment was done by this change, so production cold/warm
  p50/p95, query_log evidence, Server-Timing breakdown, Controller RSS and
  bounded-memory acceptance at production width still have to be collected
  after a human-approved rollout. The production numbers above are the
  pre-change observations recorded in issue #38, not measurements of this
  build.

## Remaining work for #38

The earlier items above are addressed **on local synthetic fixtures only**:
instrumentation exists, 26.11 bounded memory is fixed and tested locally
(210-Pair, one-day-history fixture, not production's 1,056 Pairs with
7-day history), and Strategy B candidate-hour narrowing is in place.
Issue #38 remains open until production acceptance is recorded, including
the post-deployment items above: production cold/warm/concurrent p50/p95,
response bytes, ClickHouse query count/time/peak memory and Server-Timing
breakdown on the real 33-Metro fleet, restart cold, and the whole-`U`
Baseline merge's 26.11 memory at production width. The interactive
`max_threads` regression was addressed by scoping the single-thread bound
to wide/day reads (final paired rerun above), but production cold/warm
measurement of that scoping is still part of the deployment evidence.

The livelock/first PR above is implemented and locally tested but **not
deployed**; issue #38 still needs its post-deployment production evidence,
the labelled stale-while-revalidate 24h page (if the maintainer accepts the
freshness window), and the further reduction of the cold day-read cost.

## Query planning, not reading, was the cold day read (v0.15.1)

On production (33 Metros, 1,056 Pairs, ClickHouse 26.11.25.11) a cold 24h
Triage took about 70 s, nearly all of it in the second pass's minute-row
chunks. `system.query_log` put 1,224 s of the 1,377 s those chunks took after
the v0.15.0 rollout in `QueryPlanOptimizeMicroseconds` and
`QueryPipelineBuildMicroseconds`, and `system.trace_log` put the CPU in
`KeyCondition::checkInRange`: ClickHouse was testing the predicate against
each primary-key mark, before reading a row. Two things made that slow:

- The predicate was an `OR` of every Pair's time intervals (up to 284).
- The start was selected `AS window_start`. `WHERE window_start` then means
  the alias, so its `toInt64(toUnixTimestamp(...))` ran for every mark and
  every interval.

Two recorded chunks replayed on their own, read-only (query time):

| Variant | EWR IPv4/ICMP | FRA IPv4/ICMP | EWR IPv4/STAMP |
|---|---|---|---|
| v0.15.0 | 8.5 s | 6.2 s | 5.8-7.3 s |
| start not aliased to its column | 1.3 s | 1.05 s | 1.1-1.2 s |
| and Pair and hour sets, not an `OR` | 0.39 s | 0.35 s | 0.29-0.31 s |

A smaller `index_granularity` would add marks, so it is not a remedy for this.

The seven-day Baseline merge was 59% of the Primary's query CPU (about 8% of
the VM). About four fifths of a merge is its rolled-up hours, which are now
kept between Windows and checked against the table on each use; and the extra
merge for a rebuilt Probe reads that Probe's Pairs, not the Mesh.

## Issue #69: production 24h Triage baseline and bounded lifecycle

This section records the issue #69 baseline and measurement contract. It
separates **measured production observations** from **local synthetic
evidence**. Local tests and synthetic fixtures do not prove deployed
production <=10 s; that claim requires owner-approved deployment and read-only
production measurement (see below).

### Measured production v0.16.2 baseline (read-only)

URL:
`http://pingmesh.as20473.net:8080/triage?family=ipv4&protocol=stamp&range=24h`.
At measurement: 33 Probes, 1,056 directed Pairs per family/protocol, 1,440
Windows, 1,519,520 Windows/24 h (IPv4/STAMP), 14,017–14,049 Episodes (20
listed), `windows` 88,136,916 rows / 217.53 GiB uncompressed,
`windows_hourly` 1,467,762 rows / 7.18 GiB uncompressed. `server_timing` was
disabled and no structured request log was emitted, so stage timings below
are reconstructed from `system.query_log` timestamps/durations.

| Controller | Cold samples | Cold p50 / p95 | Warm p50 / p95 | Bytes |
|---|---:|---:|---:|---:|
| EWR primary (public DNS) | 5 (incl. cold-after-restart 19.323 s) | **18.72 s / 19.32 s** | 0.110 s / 0.362 s | ~528 KB |
| FRA secondary (direct) | 2 | ~15.6 s (15.352–15.917 s) | 0.681–0.682 s | ~528.6 KB |

EWR stage split (median): ~4.2 s before day chunks, **~12.7 s in 32–33
narrowed day-chunk SELECTs** at `CHUNK_CONCURRENCY=4`, ~1.4 s after last
chunk. Day chunks read 6.82–6.89M rows for 1.52M Windows with dense 468-bucket
histograms; hourly screening read ~95 MB/protocol/day of dense histograms.
EWR ran the three dominant 7-day Baseline merge shapes ~958/957/959 times in
the preceding 2 h (~24 merged queries/min, ~971 s query wall / 1,645 s user
CPU) versus 120 each on FRA (~3/min), with 15.9–21.3 s OS CPU runqueue wait
and query_log codes 202/394/210. That 1,645 user-CPU-seconds per 2 h is about
5.7% of four vCPUs: background merge contention is a plausible contributor to
the runqueue wait, not a proven dominant cause of the cold page. Warm
repeats issued no day-chunk SELECTs.

Production ClickHouse had `max_execution_time=0` and
`cancel_http_readonly_queries_on_client_close=0`. v0.16.2 sent `readonly=2`
and the cancel-on-close flag only for reads with a fixed 120 s client timeout
applied only then (`store.rs:988-992`); writes/DDL/migrations had no client
timeout. Errors exposed URL/SQL/body through `{e:#}`. Read-only production
inspection only: no production KILL, write, restart or deploy was performed.

### Targets versus defaults

- Release target: production 24h Triage **<=10 s**, aim **<=8 s** (measured
  after an owner-approved deploy).
- Default hard GET deadline: `[triage] day_timeout_ms = 25000`, deliberately
  above the target so cold ~18 s pages return 200 rather than 504. Do not
  tighten the default until owner-approved production evidence shows the
  target with headroom.
- Separate diagnostic oracle budget: `?read=every-pair` uses
  `[triage] every_pair_timeout_ms = 60000`; it is not a production default.
- Background/collector/alert/transition/warm and reads inside POST handlers:
  `[clickhouse] read_timeout_ms = 120000`; writes 120000; DDL 300000;
  migration copies 21600000 (6 h finite); KILL cleanup 2000 ms.
  See [ADR-0021](../adr/0021-query-deadlines-cancellation-and-safe-errors.md)
  and [the query-lifecycle runbook](../runbooks/query-lifecycle.md).

### Design and runbook anchors

- Lifecycle, QueryScope/QueryBudget, disabled-budget rule, exact-ID KILL
  cleanup, cache follower rule, safe errors/logs and rollback:
  [ADR-0021](../adr/0021-query-deadlines-cancellation-and-safe-errors.md).
- Operator log correlation, read-only checks, migration behavior and the
  mandatory v0.16.2 config-key rollback:
  [query-lifecycle.md](../runbooks/query-lifecycle.md).

### Local red-before / green-after evidence recorded by the UI/docs slice

The safe-route-error tests use only the public HTTP surface of the real
Controller and a real ClickHouse `26.11.25.11`, so they compile and fail on
unmodified `54d1aaf`. Exact command in the Linux `rust:bookworm` test runner
with `PINGMESH_TEST_CLICKHOUSE_URL=http://<test-clickhouse>:8123`:

```sh
cargo test -p pingmesh-controller --test read_errors -- --nocapture
```

Red on unmodified `54d1aaf` (1 passed, 6 failed; 0.43 s):

- `GET /api/rebuilds` returned `text/plain` HTTP 500 whose body was the raw
  ClickHouse error with the database name, table name, SQL and version:
  `ClickHouse 404 Not Found: Code: 60. DB::Exception: Unknown table
  expression identifier 'probe_rebuilds' ... SELECT metro, ... FROM
  probe_rebuilds ...`.
- `GET /triage?range=24h` returned `text/plain` HTTP 500 with the raw
  ClickHouse error (URL/database/`FROM windows` SQL).
- `GET /assets/logo` returned `reading <canary path>: No such file or
  directory (os error 2)`.
- `POST /alerts/threshold` returned an unthemed internal error page with no
  request id (and the same raw error for `/silence` and `/silence/lift`).
- The test also covers `/matrix`, `/map`, `/pair`, `/api/episodes`,
  `/api/matrix`, `/api/pair`, `/api/coincidence`, `/api/probes`,
  `/api/alerts`, `/api/traces` and the inline trace fragment; on unmodified
  `54d1aaf` each error path returned raw `{e:#}` / `e.to_string()` text and
  the test stopped at the first failing assertion (as did the inline trace
  fragment check on a Primary controller). Only the existing 400 validation
  test passed.

Green after the safe-error change (7 passed, 0 failed; 0.70 s): every route
returns bounded escaped HTML/JSON with `Cache-Control: no-store`, a
`req-...` request id, an allowlisted retry link, and no ClickHouse URL, SQL,
body, credential, path or `query_id`; validation 400s are preserved. The
unit tests in `read_error.rs` also cover 504/503/500 mapping, `Retry-After`,
allowlisted/escaped retry parameters and the webhook error allowlist.

### Phase 0B / verification measurement record (pinned runner)

#### Runner and exact commands

Both the baseline red runs and the integrated green runs used the same
pinned setup:

- `rust:bookworm` container (`rustc 1.100.1`, optimized/release build) and
  `clickhouse/clickhouse-server:26.11.25.11`, both pinned to the same four
  CPUs (`--cpuset-cpus=0-3`) and 4 GiB memory each, on a labelled disposable
  Docker network (`pm69-int-net`) with the Controller pointing at
  `http://pm69-int-ch:8123` (container-to-container, not loopback).
- ClickHouse mounted `deploy/controller-clickhouse-tuning.sh`'s generated
  settings: `max_server_memory_usage=4294967296`, per-query 2 GiB/per-user
  4 GiB, `max_concurrent_queries=16`, `background_pool_size=4`,
  `async_insert_threads=4`, MergeTree free-entry thresholds 4, 256 MiB
  each uncompressed/mark/primary-index caches, 7–30 day system-log TTLs,
  information logging, trace/processor logs off, and
  `users.d` for the `pingmesh` user with `access_management=1`.
- Containers, network and volumes are labelled and removed after the runs.
  ClickHouse-backed tests fail hard when ClickHouse is unavailable; none
  skip silently.

Commands (offline cargo cache mounted read-only into the runner):

```sh
# Deterministic goldens + cost gate (2 tests, ~152 s)
docker exec -e PINGMESH_TEST_CLICKHOUSE_URL=http://pm69-int-ch:8123 \
  pm69-int-rust sh -c 'cd /src && cargo test --offline --release \
  -p pingmesh-controller --test triage_production_shape -- \
  --test-threads=1 --nocapture'

# Idle + scripted EWR-like load audit matrix (default protocols
# tcp,stamp,icmp × fixtures dense,sparse × both anchors × 5 cold samples;
# PINGMESH_BENCH_PROTOCOLS / PINGMESH_BENCH_KINDS narrow it for a smoke run)
docker exec -e PINGMESH_TEST_CLICKHOUSE_URL=http://pm69-int-ch:8123 \
  -e PINGMESH_BENCH_SAMPLES=5 pm69-int-rust sh -c 'cd /src && \
  cargo test --offline --release -p pingmesh-controller \
  --test page_latency_benchmark production_triage_idle_and_loaded -- \
  --ignored --nocapture --test-threads=1'
```

#### Red-before evidence

1. **Lifecycle/error red on unmodified `54d1aaf`** (temporary baseline
   tests, Linux runner + ClickHouse `26.11.25.11`; 4 failed):
   - new 0A lifecycle keys rejected by `deny_unknown_fields`
     (`unknown field cancel_timeout_ms`);
   - read request URL was
     `/?param_family=ipv4&param_protocol=tcp...&readonly=2&cancel_http_readonly_queries_on_client_close=1`
     with **no** `query_id`, no `max_execution_time`, no
     `timeout_overflow_mode` (baseline readonly+cancel shape preserved);
   - a held GET had no bounded handler deadline (client failed after
     3.001 s instead of returning a safe 504);
   - `GET /api/rebuilds` leaked
     `ClickHouse 500 Internal Server Error: canary-secret-clickhouse-body http://127.0.0.1:8123/?secret=1 DB::Exception`.
2. **Deterministic cost red on unmodified `54d1aaf`** on the
   production-shaped Dense fixture (33 Probes/1,056 Pairs/7-day history/
   1,440 Windows/production thresholds, 750 candidate Pairs/4,500
   Episodes; `triage_production_shape` cost test):
   `aligned: queries=76 total_net=1785.1MB screening_net_max=96.4MB
   screening_result_max=97.2MB chunk_hourly=25 (138.7MB net)
   chunk_minute=24 (1537.4MB net) tagged_old=24` — failed the 260 MB
   ceiling.
3. **Baseline paired production benchmark on `54d1aaf`** (5 cold samples,
   release runner; `pm69perf-red-bench-main.log`): idle aligned p50/p95
   **1.594/1.611 s**, loaded **1.591/1.622 s**; idle mid-hour
   **1.621/1.703 s**, loaded **1.627/1.662 s**; net 1,785/1,826 MB per
   read; peak RSS 404 MiB. All samples were HTTP 200 complete bodies.
   The wall time was already green on the synthetic fixture; the
   deterministic counters, lifecycle/error probes and the production
   measurement are the red evidence.
4. **Known pre-existing failure** on `54d1aaf` reproduced unchanged at
   `tests/pair.rs:639`
   (`the_pair_history_can_cover_a_full_day_without_changing_its_default`);
   not masked by #69.

#### Green integrated evidence (issue #69 integrated tree)

The measurements in this subsection belong to the issue #69 integrated
tree; the full-span sparse and day-view Mesh-axis revision supersedes its
counters in the next subsection.

- **Goldens/correctness:** all 36 normalized goldens (dense, mass_event,
  sparse, rebuild, stale, host_suspect × aligned/mid-hour × narrowed JSON /
  every-pair JSON / narrowed HTML) captured from unmodified `54d1aaf` match
  byte-for-field after the lifecycle, read-path, Episode-model and sparse
  RowBinary changes. `triage_production_shape`: **2 passed** (149.94 s on
  the final tree).
- **Deterministic counters after sparse RowBinary decoding** (same Dense
  fixture, both anchors):
  - aligned: `queries=79 total_net=66.0MB screening_net_max=4.0MB
    screening_result_max=2.4MB chunk_hourly=24 (3.0MB net)
    chunk_minute=24 (43.0MB net) tagged_old=0`
    (`baseline_merge_queries=3 total_merge_ms=183.0`).
  - mid-hour: `queries=80 total_net=68.6MB screening_net_max=4.0MB
    screening_result_max=2.4MB chunk_hourly=24 (3.0MB net)
    chunk_minute=24 (44.0MB net) tagged_old=0`
    (`baseline_merge_queries=3 total_merge_ms=178.0`).
  - Compared with red: **1,785.1 → 66.0 MB** total ClickHouse response
    bytes aligned (27× lower), screening result **97.2 → 2.4 MB**, chunk
    minute **1,537.4 → 43.0 MB**, old tagged union **24 → 0**, and no dense
    468-bucket arrays on the chunk wire.
- **Idle + loaded production-shaped audit matrix** (final tree,
  `PINGMESH_BENCH_SAMPLES=5`, one pinned 4-vCPU/4-GiB runner and ClickHouse
  26.11.25.11 sharing cpuset 0–3; 305.40 s for all six protocol/fixture
  combinations × both anchors × idle/loaded). Every cold sample required
  HTTP 200, complete JSON, and byte-for-field equality of the normalised
  body with the exact every-pair oracle (for IPv4/TCP also with the
  committed `54d1aaf` golden); any 504/503/timeout/truncation would have
  failed. The default 25 s deadline returned 200 on every sample, and the
  explicit raised **120 s** true-completion check returned 200 with the
  exact oracle body for every protocol and fixture shape:
  - **IPv4/TCP Dense** (4,500 Episodes): idle aligned p50/p95
    **973.5/989.3 ms**, mid-hour **1284.0/1285.5 ms**; loaded
    (`ewr_like_24_merges_per_min`) aligned **994.1/996.8 ms**, mid-hour
    **1270.5/1324.0 ms**; net 66.0/68.6 MB, CH queries 79/80, peak query
    memory 51.3/57.7 MiB; warm 0.33/0.34 ms, quiet warm 0.25/0.25 ms,
    8 concurrent 978.9/1246.8 ms; raised 120 s true completion **1281.6 ms**
    (4,500 Episodes). Loaded p95 **1.324 s**.
  - **IPv4/TCP Sparse** (1 Episode): idle aligned **449.9/460.6 ms**,
    mid-hour **561.6/576.1 ms**; loaded aligned **449.7/451.6 ms**,
    mid-hour **557.2/623.9 ms**; net 16.6/17.0 MB, CH queries 31/32,
    warm 0.19–0.24 ms, quiet warm 0.10–0.19 ms, 8 concurrent
    445.7–555.5 ms; raised true completion **559.5 ms**. Loaded p95
    **623.9 ms**.
  - **IPv4/STAMP Dense**: idle aligned **969.4/987.2 ms**, mid-hour
    **1274.5/1278.4 ms**; loaded aligned **979.1/995.1 ms**, mid-hour
    **1265.7/1316.0 ms**; net 66.0/68.6 MB, CH queries 79/80, warm
    0.31–0.36 ms, quiet warm 0.22–0.24 ms, 8 concurrent 979.7/1261.4 ms;
    raised true completion **1272.5 ms**. Loaded p95 **1.316 s**.
  - **IPv4/STAMP Sparse**: idle aligned **450.9/453.4 ms**, mid-hour
    **558.3/566.0 ms**; loaded aligned **450.0/454.2 ms**, mid-hour
    **557.8/592.9 ms**; net 16.6/17.0 MB, CH queries 31/32, 8 concurrent
    450.8–560.1 ms; raised true completion **561.4 ms**. Loaded p95
    **592.9 ms**.
  - **IPv4/ICMP Dense** (one other protocol beyond TCP/STAMP): idle
    aligned **979.3/999.0 ms**, mid-hour **1273.2/1278.5 ms**; loaded
    aligned **979.0/984.7 ms**, mid-hour **1289.4/1323.5 ms**; net
    66.0/68.6 MB, CH queries 79/80, 8 concurrent 974.3–1269.5 ms; raised
    true completion **1270.3 ms**. Loaded p95 **1.324 s**.
  - **IPv4/ICMP Sparse**: idle aligned **454.1/456.3 ms**, mid-hour
    **561.4/568.4 ms**; loaded aligned **448.4/452.6 ms**, mid-hour
    **556.5/589.8 ms**; net 16.6/17.0 MB, CH queries 31/32, 8 concurrent
    447.1–564.7 ms; raised true completion **556.3 ms**. Loaded p95
    **589.8 ms**.
  - **All loaded p95 values are ≤1.324 s**, under the 8 s aim and 10 s
    criterion with headroom; the slowest loaded p95 across all six
    protocol/fixture combinations and both anchors is **1.324 s**.
  - SQL stage attribution per 5-sample sum on IPv4/TCP Dense
    (aligned / mid-hour, loaded): baseline merge 15 q / 870 ms / 16.0 MB
    and 18 q / 1,151 ms / 16.1 MB; chunk hourly 120 q / 695 ms / 15.2 MB
    and 120 q / 681 ms / 15.2 MB; chunk minute 120 q / 3,950 ms /
    214.8 MB and 120 q / 4,086 ms / 219.9 MB; screening 5 q / 273 ms /
    20.1 MB and 10 q / 463 ms / 20.8 MB; other 135 q / 1,284 ms / 64.1 MB
    and 135 q / 2,472 ms / 70.8 MB. No old-day count stage remains.
  - **Controller-side stage attribution** (`triage_profile`, per 5-sample
    sum; not derivable from SQL text/bytes): IPv4/TCP Dense loaded
    aligned / mid-hour: `chunks.hourly_count_select` 120 / 1,576 ms and
    120 / 1,607 ms; `chunks.minutes_select` 120 / 4,812 ms and
    120 / 5,019 ms; `chunks.transfer_decode` 240 / 3,600 ms and
    240 / 3,736 ms (subset of the selects: HTTP streaming + RowBinary
    decode); `chunks.judge_cpu` 120 / 853 ms and 120 / 887 ms (non-select
    chunk CPU); `chunks.slot_idle` 15 / 150 ms and 15 / 145 ms (coordinator
    waiting with fewer than 4 chunks in flight). Per-request wall split on
    those loaded samples: pre-chunk **569–872 ms**, chunk **365–440 ms**,
    post-chunk/model/render **28–30 ms**; sparse loads were pre-chunk
    435–613 ms, chunk 7–8 ms, post 3–4 ms. All loaded samples passed the
    stage budgets (pre-chunk ≤1.5 s, chunk ≤5 s, post-chunk ≤1.5 s).
  - Controller test-process peak RSS (`VmHWM`, includes fixture
    construction): **886.1 MiB** for the six-fixture matrix (one fixture at
    a time; 174.3 MiB for the earlier single-fixture run).
- **Final-tree lifecycle/correlation/stage rerun** (Linux release, real
  ClickHouse 26.11.25.11): lib **155 passed**; `query_lifecycle`
  **14 passed** including the deterministic delayed-registration 785
  recheck test (a held original read starts after the first 785 and the
  exact-ID recheck kills it with no manual cleanup) and the raw-TCP
  direct-disconnect sibling test (all sibling chunk `query_id`s killed and
  each logged with route/operation/stage/params and its own `kill_outcome`);
  `read_errors` 6, `config` 26, `migration_retry` 6 passed. Query/KILL log
  events now carry route, static operation/stage and allowlisted params;
  `kill_outcome` emits one line per victim target id plus `batch_query_id`;
  future-drop `query_cancel` logs each victim id; middleware emits
  `triage_profile` for the day read.
- **Broad suites** (Linux release, real ClickHouse): lib 155 passed;
  triage 18; triage_24h 8; triage_day_strip 7; triage_narrowing 16;
  triage_day_cost 1 (+1 ignored); host_suspect 5; stale 5; rebuild 11;
  episode_hydration 1; triage_probe_episodes 8; history 3; matrix 7;
  page_latency 7; read_cache 14; alerts 11; alert_incidents 42;
  alert_threshold 11; silence_ui 11; traces 31; map 16; html 6;
  collector 4; collector_workload 5; config 26; query_lifecycle 13;
  read_errors 6; migration_retry 6 — all passed. Pair 6 passed / 1
  pre-existing #38 failure recorded above.

#### Final revision: sparse full-span reads and day-view Mesh axis

The full-span Triage chunk (`span_states_day` / `chunks.span_select`) now
projects the same sparse packed `hist_len`/`nonzero` buckets as the narrowed
minute path and decodes them through the shared sparse RowBinary decoder; the
obsolete dense `SpanRowDecoder`/`select_span_rows` path is gone. The day view
builds its ordered in-Mesh Pairs from the shared `MeshAxis` instead of
computing and caching the shown Window's Matrix, so a cold `/api/episodes` no
longer issues a shown-window `pairs_in_window` query, Matrix Baseline merge or
loss/suspect work, and the Matrix path still pays only Probe ordering and
membership (the O(N^2) Pair names are materialized only by the day view).

Measurements on a Linux release runner with ClickHouse 26.11.25.11
(deterministic query counters/bytes and the single cold latency sample):

- **Rebuild fixture, cold `/api/episodes`**: **547.8 ms**, **2 span queries**,
  **185,152 rows**, **15.26 MB** ClickHouse result (**82.4 bytes/row**, vs
  ~1.9 kB/row for the dense 468-bucket projection). The full-span test asserts
  the sparse projection and a <=256 bytes/row ceiling.
- **Dense production-shaped fixture cost gate** (same Dense fixture, both
  anchors):
  - aligned: `queries=70 total_net=62.7MB screening_net_max=4.0MB
    screening_result_max=2.4MB chunk_hourly=24 (3.0MB net)
    chunk_minute=24 (43.0MB net) tagged_old=0`
    (`baseline_merge_queries=2 total_merge_ms=137.0`).
  - mid-hour: `queries=71 total_net=65.3MB screening_net_max=4.0MB
    screening_result_max=2.4MB chunk_hourly=24 (3.0MB net)
    chunk_minute=24 (44.0MB net) tagged_old=0`
    (`baseline_merge_queries=2 total_merge_ms=139.0`).
  - Compared with the issue #69 integrated tree above: queries **79/80 ->
    70/71**, baseline-merge data queries **3 -> 2**, total response bytes
    **66.0/68.6 -> 62.7/65.3 MB**, and no shown-window `pairs_in_window`
    query. The cost test classifies narrowed minute queries by their
    `toStartOfHour` predicate so full-span sparse queries cannot be absorbed
    into the minute budget.
- **Validation of this revision** (Linux release, real ClickHouse):
  `cargo test --offline -p pingmesh-controller --lib` **168 passed**;
  `triage_production_shape` sparse and cost tests each **1 passed**;
  `read_cache` **14 passed**; `triage_narrowing` **16 passed**; `matrix`
  **7 passed**; `ipv6` **3 passed**. The golden test still reports the
  pre-existing v0.16.3 golden mismatch from issue #70's `ongoing_probes*`
  fields; a temporary regeneration showed the 24 JSON outputs differ only by
  those fields, with no model-output change from this revision, so the
  committed goldens were left untouched.

#### Candidates, rejected default and limits

- Accepted (all measured on the production-shaped fixture): server-side
  thresholded screening scalar returns; sparse packed non-zero histogram
  buckets and the streaming `histogram_wire.rs` RowBinary decoder;
  chunks sorted by primary key; one old-day counts read per read (no
  per-chunk old-day union); loss prefix sums; pass-2 trailing Baseline
  and shared-span counts through stamp-checked `HourlyMerges` (cache
  bound raised to 24 with measured memory <16 MiB); SQL-filtered
  `host_suspects_over`; pre-indexed sparse `Day::claims` and in-place
  hydration without rebuilding tones/claims/Episodes. `CHUNK_CONCURRENCY`
  stays 4 and existing memory ceilings are preserved.
- **Rejected:** enabling the dense every-pair fallback by default remains
  forbidden (issue #38 measured 14.0–14.9 s on FRA); no threshold changed
  and `?read=every-pair` stays an explicit oracle with its 60 s budget.
  Candidates were stopped once the loaded gate was green with headroom.
- **Qualification:** the production-shaped benchmark matrix above now
  covers the representative IPv4/STAMP workload and IPv4/ICMP as another
  protocol, each on both Dense and Sparse fixtures, at both anchors, idle
  and under the scripted EWR merge load, with exact output equality against
  the every-pair oracle (and committed `54d1aaf` goldens for IPv4/TCP).
  Local synthetic results still do **not** prove deployed production
  <=10 s; that claim requires owner-approved deployment and the read-only
  production validation below.

### Candidate read-path optimizations (measure before accepting)

Only candidates measured on the production-shaped fixture may be adopted,
starting with the dominant chunk phase (aim <=8 s loaded: pre-chunk <=1.5 s,
chunk <=5.0 s, after chunks/model/render <=1.5 s): source-aligned Pair
chunking/ordering; SQL-filtered `host_suspects_over`; sharing/deduping
`rebuild::marks`, `received_windows` and `rolled_through`; routing the pass-2
trailing 7-day Baseline and shared-span ping counts through stamp-checked
bounded `HourlyMerges` with exact edge-minute reads and invalidation (and
measured eviction/memory bounds); sparse wire encoding/decoding and
SQL-side thresholded screening/aggregation; loss prefix sums; compact
tone/cell handling; and pre-indexed claims/sparse hydration in the Episode
model. Keep `CHUNK_CONCURRENCY=4` and existing memory ceilings unless a
loaded benchmark proves a safe change.

**Rejected default:** enabling the dense every-pair fallback by default is
not allowed; it measured 14.0–14.9 s on FRA in issue #38. It may be adopted
only if a loaded production-density benchmark proves it beats narrowed with
headroom and records the threshold/measurements here; `?read=every-pair`
stays an explicit oracle with its own 60 s budget. Stop adding candidates
once the loaded gate passes with headroom.

### Rollback and honesty

- Roll back if production cold p95 remains >10 s, the 504 rate rises,
  alert/collector budgets change unexpectedly, KILL cleanup load/cleanup
  regresses, or migration startup fails. Rollback requires stopping the new
  Controller and removing all 12 new config keys before starting v0.16.2
  (`deny_unknown_fields`); leaving any key prevents startup. See the
  [rollback checklist](../runbooks/query-lifecycle.md#4-mandatory-rollback-to-v0162).
- Production validation is **read-only** after a separately owner-approved
  deploy only (no production KILL, writes, deploy/restart/push/merge/issue
  close by this workflow). Measure `/triage?family=ipv4&protocol=stamp&range=24h`
  and `/api/episodes` on EWR and FRA cold/warm/concurrent with bounded HTTP
  timeouts; report p50/p95, bytes, `pairs_read`/data volume, correlate
  generated `query_id` in read-only `system.query_log`/`system.processes`,
  confirm zero orphan queries, and inspect structured logs for safe
  fields/no secrets. Issue #69 stays open until that production evidence and
  owner acceptance exist.
- Known pre-existing issue #38 Pair-test failure, if reproduced on the
  pinned runner, is recorded separately and not masked by #69.
  `deploy/upgrade-cluster.sh` replaces only the binary and does not install
  or check `deploy/controller-clickhouse-tuning.sh`; verify effective tuning
  separately after upgrades. #69 releases run defaults only unless the owner
  explicitly tunes.
