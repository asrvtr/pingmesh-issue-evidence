# 08: A day read that judges many Pairs must not hold the Mesh in the Controller

**What to build:** the 24-hour range answers on a real 33-Metro Mesh without
taking the Controller's memory with it, and ClickHouse's own limit stays
where the VM's memory allows.

The 24h range answered `Code: 241 ... MEMORY_LIMIT_EXCEEDED` again after
ticket 06 shipped, this time on the Controller's side. One 24h page load
read 2.27 GiB of `windows` rows into the Controller (1.81 million rows, a
dense histogram each) and left it at 5.9 GiB resident on an 8 GB VM.
ClickHouse derives its memory limit from available memory, so its maximum
fell to about 576 MiB and even the Pair page began answering 500.

Two causes, both fixed here:

1. **The narrowing let almost the whole Mesh through.** It asked whether a
   Pair lost *any* Ping anywhere in the day; on 33 Metros, 899 of 1,056
   Pairs have at least one. Loss is judged by the Matrix over the trailing
   `loss_windows`, with `loss_min_pings` Pings, over the limit, and with a
   loss in the last `loss_recent_windows`. The narrowing now asks that
   question (counts only, no histogram, no window-function blowup), so a
   lone lost Ping no longer makes a Pair a suspect.
2. **`span_states` held every judged Pair's day at once.** It read all the
   rows for all Pairs in one `select`, then built the whole map before
   judging any. It now reads the rows a bounded chunk of 16 Pairs at a
   time and drops them before the next chunk. The day still judges the
   same Pairs and gives the same states, including the `every-pair` read
   (and the now-agreeing `span_states` callers).

**Blocked by:** None.

**Status:** resolved

- [x] A Pair whose only loss is a lone Ping below the threshold is not read by the narrowed day range.
- [x] A Pair bad by loss over the trailing span (including loss before the range) is still read.
- [x] The narrowed and every-pair reads still give the same Episodes for a wide Mesh.
- [x] The day read's ClickHouse queries stay under the memory ceiling in `tests/triage_day_cost.rs`.
- [x] Reading a day with more Pairs than one chunk holds gives the same states as reading them in one go.

## Answer

Controller-only: `crates/controller/src/narrowing.rs` and
`crates/controller/src/timeline.rs`, with a new case in
`crates/controller/tests/triage_narrowing.rs`. The 24h read no longer holds
the Mesh in the Controller, so ClickHouse keeps the memory its VM gives it
without the 4 GiB `max_server_memory_usage` workaround.
