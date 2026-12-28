# 06: A day is read without holding it in memory

**What to build:** the 24-hour range answers on a Controller whose ClickHouse has a few hundred
megabytes, instead of killing the query.

In production `/triage?range=24h` timed out, and ClickHouse answered:

```
Code: 241. DB::Exception: (total) memory limit exceeded: would use 574.66 MiB
(attempt to allocate chunk of 0.00 B), current RSS: 488.61 MiB, maximum: 556.10 MiB.
(MEMORY_LIMIT_EXCEEDED)
```

**Blocked by:** 02, 03.

**Status:** resolved on branch `claude/triage-24h-memory` (`d70aa30`, `c278ad0`). **Not merged to
`main`.** The branch is pushed; `main` still carries the failing code.

- [x] A day's read holds a bounded slice of the histograms, whatever the mesh's width.
- [x] The Episodes a day produces are unchanged, judged against the `?read=every-pair` oracle.
- [x] The narrowing pass still produces a superset of the possibly-bad Pairs.
- [x] A regression test fails on the old code and passes on the new one.
- [x] A Controller install tells ClickHouse how much memory it may have, and says so when it cannot see it.

## Answer

**The cause was not the one predicted, and the difference matters.** The guess was that the narrowing
pass or `span_states` materialised 1,440 Windows per Pair, so the cost grew with the mesh. It does not.
ClickHouse materialises a whole *block* of a column per reading thread, and the default block is 65,409
rows. A Window's `histogram` is 468 dense `UInt32` buckets, about 1.8 kB a row. So

    468 buckets x 4 bytes x 65,409 rows ~ 117 MiB of histogram per reading thread

**independent of how many Pairs the mesh has.** ClickHouse's own error names the column it was reading.

That reframes the bug. It was never a size the deployment outgrew: the per-block cost was always over
a 556 MiB budget, and the failure starts at **six Metros / 30 Pairs** — the width the feature was built
and tested at. It passed in testing only because the test server had more memory than production's.

**What was built** (`d70aa30`), in `narrowing.rs`, `history.rs`, `store.rs`, `timeline.rs`, `pair.rs`,
`rebuild.rs`:

1. `max_block_size = HISTOGRAM_BLOCK_ROWS` (512) on every query that reads a histogram: about 0.94 MiB
   a block instead of 117 MiB. This is the whole fix; the rest is why it is also faster.
2. The narrowing's combined suspects query is split in two, so the **loss** question never touches the
   histogram column at all.
3. The p50 is found inside the column —
   `arrayFirstIndex(c -> c >= intDiv(answered + 1, 2), arrayCumSum(histogram))` — using the stored
   invariant that the buckets sum to `answered`, which `check_window` already enforces.
4. `FINAL` dropped from both narrowing queries. Safe for a specific reason: both are a `max` over
   Windows, and a `max` over more rows can only *add* a Pair to the superset, never remove one. Read
   bytes 4.78 -> 2.31 GiB, wall 1.17 -> 0.71 s.
5. The Baseline's shared-days histogram merge replaced by `history::merged_ping_counts`.
6. The Pair filter pushed into SQL (`history::pair_filter`).
7. The `usize::try_from` failure branch now lets a Pair **through** rather than skipping it: a narrowing
   pass may only ever err towards reading too much.

**What it bought.** `GET /api/episodes?range=24h`, 4 GiB cap:

| mesh | before | after |
|---|---|---|
| 6 Metros / 30 Pairs | 0.47 s, 198-218 MiB | 0.48 s, **32 MiB** |
| 30 Metros / 870 Pairs | 5.85 s, 604-619 MiB | 2.99 s, **76-77 MiB** |
| 60 Metros / 3,540 Pairs | 14.11 s, 416-635 MiB | 7.53 s, **142-160 MiB** |

The HTML page at 30 Metros: 6.34 s / 623 MiB -> 3.23 s / 76 MiB. The shape is what matters: peak memory
is now flat across mesh width. What moves it is thread count, not Pairs.

**Correctness.** Checked against `?read=every-pair` at 6, 12, 18, 24 and 30 Metros, tcp and icmp: every
Episode list identical, and the narrowing produced the *same superset* of Pairs before and after, not
merely the same Episodes.

**The regression test** is `crates/controller/tests/triage_day_cost.rs`, reading
`system.query_log.memory_usage`: `a_day_read_holds_a_bounded_slice_of_the_histograms` (30 Pairs, 48 MiB
ceiling) and an `#[ignore]`d `a_wider_mesh_does_not_make_the_server_hold_more` (210 Pairs, 96 MiB).
Both fail on the old source (86.3 / 157.7 MiB) and pass on the new (9.1 / 18.1 MiB).

**One existing assertion changed**, in `triage_narrowing.rs::the_day_costs_a_few_queries_not_one_per_window`:
`narrowed <= every + 3` became `+ 4`, because splitting the suspects query in two is the fix. The
property that test defends is "the day is not read as 1,440 Matrices", and 4 is as far from 1,440 as 3.
The other two assertions in it are untouched.

**The install side** (`c278ad0`): `CH_MEMORY_BYTES=4294967296` writes
`config.d/pingmesh-memory.xml` with an explicit `<max_server_memory_usage>`, and after start-up the
installer asks `system.asynchronous_metrics` for `CGroupMemoryTotal` / `OSMemoryTotal` and warns by name
when ClickHouse can see less than it was given. Three tests in `deploy/tests/test_installers.py`.

## Not verified

- **Where production's 556 MiB comes from is still unknown.** Nothing in this repository sets any
  ClickHouse memory setting. ClickHouse takes 0.9 x what it can see, and 556.10 / 0.9 = 617.9 MiB — on a
  VM `deploy/pingmesh-vultr` provisions with `CONTROLLER_MIN_RAM_MB = 8192`. So either a cgroup limit or
  a VM smaller than the plan. The new installer warning will name it on the next install; until then it
  is unexplained, and the 4 GiB budget will not be granted on that box.
- The before/after figures are from the Claude cloud container, not from the production Controller.
