# Record of the long-haul packet-loss investigation, and how to continue it live

Relates to [ADR-0008](0008-loss-is-judged-over-fifteen-minutes.md) (the threshold change) and
[ADR-0006](0006-host-firewall-instead-of-vultr-firewall-group.md) (the host firewall).

## Context

Slack showed `FIRING red (ipv4 tcp): Pair itm -> sea is degraded (both directions)` repeatedly, on long-haul Pairs to Asia, Africa and Hawaii. The owner's position: **1% loss is already bad and 2% is an outage**, so the answer cannot be "raise the thresholds until it stops". The questions were whether the Alert is a false positive, and whether the Agent times out too soon.

This ADR records what was checked, what was ruled out, what is still open, and how to continue on a live system, so that a later debugging session (for example Claude Code on a laptop with access to the production orchestration) starts from the evidence and not from scratch.

## What was checked, and the result

An independent review (a separate model given the code and the symptoms, not our conclusion) covered the Agent, nftables rules, Window accounting and the classifier.

| Question | Finding |
|---|---|
| Does the Agent invent loss? | No. A Ping is lost only if connect fails at once or no handshake completes within `PING_TIMEOUT` (900 ms). Each Ping uses a fresh socket and closes with RST. |
| Is 900 ms too short? | Not for these paths: intercontinental round trips are 100 to 350 ms. A reply later than 900 ms means queuing that is itself a fault, and it is counted as lost. `deploy/diagnose-pair` measures how many answers arrive late (up to 5 s) so this can be checked per Pair. |
| Is the 2-of-60 rule too twitchy? | Yes. One minute is too few samples to separate 1% from chance. At a true 1% loss it flapped 12 times a day and still missed onsets. Fixed by ADR-0008. |
| Can a result be counted in the wrong Window? | Rarely: a late Ping result could reopen a Window that was already taken and overwrite it. Fixed in the Agent (`closed_before` in `windows.rs`; late results are dropped and logged as `dropped a late Ping result`). |
| Do the Window numbers add up? | Yes: `sent`, `answered` and the histogram are taken from one Window object; the Controller counts `lost = sent - answered`. |

The advisor's probability split for the Alerts seen: about 80 to 85% real but small loss amplified by the old threshold, about 10% a conntrack or firewall artifact, the rest small. **The 10% case was not ruled out, and nothing here proves the loss is real.** ADR-0008 makes the Alerts honest about 1% and above; it does not say where the loss comes from.

## Still open

1. **Is the loss real (on the path) or ours (a host or firewall effect)?** Distinguishing facts:
   - Real path loss is usually **one-way or Pair-specific**, and shows in `mtr` as loss that continues to the last hop. It tends to correlate across Pairs that share a transit.
   - Host artifacts hit **every Pair into or out of one Probe**, correlate with Probe CPU or `conntrack` pressure, and appear in both families.
   - Issue #25 was investigated in a read-only session on 2026-12-21; see the addendum at the end of "Still open".
2. **Does the Agent's own SYN rate matter?** Each Probe makes about 1 SYN per second to each of 31 peers, plus 31 inbound, with a fresh 5-tuple each time. Check the Probe's conntrack table count against its limit, and the nft drop counters.
3. **Does ECMP matter?** Fresh source ports per Ping spread over ECMP paths, so a single bad member of an ECMP group shows as steady low loss (1 in N) on one Pair. The Pair page's table of recent lost Pings lists source ports; a cluster in one port range points at a flow-hash-dependent path.
4. **Is the loss on the first or the last hop?** Needs history: ticket 22 (traceroute and mtr history, decided: `mtr --report`, both directions).

### Issue #25 addendum to item 1 — archived mtr trace loss (session of 2026-12-21)

**Outcome for the four suspects.** Three are ruled out for the host scope they can be tested in (server load,
kernel policers/qdiscs, sysctls); one is confirmed in a narrow scope (netfilter/conntrack table-full on two
Probes, 20 packets in 33 s — not the fleet-wide cause). The leading explanation for the archived trace loss is a
trace-measurement artifact (strongly supported, partly proved): ECMP path/address variation plus mtr per-TTL
reply accounting and a parser that skips extra-address lines. Real path loss remains on Pairs involving `jnb`
(7.3% Ping loss). All proposals below are unreviewed suggestions, not proven fixes, and no Alert threshold is
changed.

**Guardrails.** Read-only throughout: no deployment, config push, package install, sysctl/firewall change,
migration, commit or GitHub write; no active `mtr`, `deploy/diagnose-pair` or load test; no containers.
Live checks were bounded (`timeout`) read-only ClickHouse `SELECT`s on the Primary over SSH and read-only SSH
to Probes through a Controller; credentials were read remotely and never printed. No repo code was changed;
pre-existing uncommitted work was left untouched.

**Feedback loop (deterministic, stdlib only; artifacts in `/tmp` on the investigating laptop, not in the repo).**

- Command: `timeout 120 python3 /tmp/analyze_traces.py /tmp/pmesh_traces.ndjson`
- Redacted output: `loaded rows=16851 range=1797732788..1797856706 unique_traces=16851`,
  `by_kind=clean:30 dest_loss:9820 middle_only:6967 unreached:34`,
  `traces_with_any_hop_loss=16821 (99.8%)`, `invariant_adr0010: bad_middle=0 bad_dest=0 unreached_with_ttl=0`,
  `LOOP=GREEN`, exit 0.
- Controls: `timeout 60 python3 /tmp/analyze_traces.py /tmp/pmesh_traces_min.ndjson 4` (4-row minimised
  sample, floor lowered to 4) gives `LOOP=GREEN`, exit 0, reproducing `dest_loss`/`middle_only`/`unreached`;
  `/tmp/pmesh_traces_red_only_middle.ndjson` (middle-only loss) gives
  `LOOP=RED: no destination-loss traces to reproduce symptom`, exit 1. The loop fails closed when the symptom
  is absent; the default 100-row floor rejects the 4-row sample if the second argument is omitted.
- Other artifacts: `/tmp/pm_chq.py` (read-only ClickHouse helper), `/tmp/pmesh_traces.ndjson`
  (16,851 traces, 2026-12-20 02:13:08 → 2026-12-21 12:38 UTC), `/tmp/pmesh_raw_sample.ndjson` (681 traces
  with `raw`), `/tmp/pmesh_ping_pairwin.ndjson` (lossy Pair windows only; absence means zero loss),
  `/tmp/pmesh_ping_by_min.ndjson`, `/tmp/pmesh_health.ndjson`, `/tmp/pmesh_probe_audit.ndjson`.
- Extract provenance: the classification, raw analysis and Ping join use `/tmp/pmesh_traces.ndjson`
  (16,851 traces); the load join and the completion-time concurrency/periodic analysis use
  `/tmp/pmesh_last.csv` (17,103 traces: 17,091 joined to 68,995 health rows, 12 missing, 9,984
  `dest_loss`). The 252-trace difference is a later extract; each figure names its extract.
- Live re-check after the snapshot: **17,209 traces**, latest `started_at` 2026-12-21 13:02:59 UTC, so production
  is active and the archive is a stable slice of it.

**Trace-sample classification (16,851 traces, recomputed from hop arrays).**

| class | n | share |
|---|---:|---:|
| `clean` (no hop loss) | 30 | 0.2% |
| `middle_only` (ignored per ADR-0010) | 6,967 | 41.3% |
| `unreached` (destination did not answer) | 34 | 0.2% |
| `dest_loss` (`reached=1`, last-hop loss ≥ 0.5%) | 9,820 | 58.3% |
| any hop loss | 16,821 | 99.8% |

- ADR-0010 invariants hold: `bad_middle=0`, `bad_dest=0`, `unreached_with_ttl=0`.
- Last-hop loss among `dest_loss`: min 10%, median 40%, max 90%. Last-hop `sent`: 10 in 7,540 (76.8%),
  less than 10 in 2,280 (23.2%).
- Proximity of the counted loss: `first_lossy_ttl ≤ 2` in 48/9,820 (0.5%); `≥ 5` in 9,718/9,820 (99.0%) —
  deep, not the first hop(s) next to the Probe.
- Spread: every one of the 33 source Probes has `dest_loss` traces to 44–100% of its traced destinations
  (14 sources reach ≥28 destinations, 8 reach 32); no single Probe row/column. Top destinations: `jnb` 1,174
  from 32 sources, `tlv` 691, `blr` 502, `itm` 477. Top Pairs: `ewr→blr` 91%, `ewr→del` 99%, `sea→itm` 87%.
- By family: IPv4 6,000/8,485 (70.7%), IPv6 3,820/8,366 (45.7%). By reason: transition 6,601/9,857 (67.0%),
  periodic 3,214/6,982 (46.0%), manual 5/12 (41.7%).

**Trace vs Ping in the same minute** (independent join to lossy Pair windows; absence of a window row means zero
loss; still zero when the previous minute is included):

- 6,486 traces have last-hop loss ≥ 30%. Deterministic stride sample of 300: **245/300 (81.7%) had zero
  same-Pair, same-family, same-protocol Ping loss in the completion minute**; 216/300 had none in either the
  completion or previous minute. Periodic-only: **88/89 (98.9%)** zero same-minute Ping loss.
- Positive control where Ping agrees: `sea→jnb` IPv4 TCP trace 60% last-hop loss and Ping 35/60 lost in the same
  minute.
- Caveat: a window holds 60 Pings per protocol/family, so this rules out large (>10%) trace loss being real path
  loss on the same flow class; it says nothing about sub-10% loss.

**What the raw mtr reports show** (681-trace sample; `parse_report` in `crates/agent/src/trace.rs` keeps only
`N.|--` lines and skips extra-address lines, asserted by its unit test):

- 676/681 raw reports contain ECMP extra-address lines (the initial loop said 681/681; the 5 exceptions are
  single-address `atl` traces).
- The destination address appears at an earlier TTL in a skipped extra-address line in
  **72/410 (17.6%) of `dest_loss` raws** (0 appear on an earlier main line). By last-hop `sent`:
  **72/73 (98.6%)** of `sent<10` `dest_loss` raws do; **0/337** of `sent=10` ones do. This subset is a direct
  parser/accounting artifact: destination replies at the earlier TTL are discarded and the last hop's loss is
  computed over the leftover partial sample.
- Same main-hop address repeated across several TTLs: 368/410 (89.8%) of `dest_loss` vs 226/267 (84.6%) of
  `middle_only`.
- A silent `???` hop immediately before the last parsed hop: 191/410 (46.6%) of `dest_loss` vs 5/267 (1.9%) of
  `middle_only` (initial loop's 40.9%/3.8% — a definitional difference in "penultimate"; any silent hop occurs
  in ~90% of both classes).
- Controller code (`crates/controller/src/traces.rs`) computes `reached` as "last parsed hop's address equals the
  destination" and `first_lossy_hop`/`verdict` look only at that parsed last hop. With path-length variation and
  a partial `sent`, the stored last-hop loss can be an accounting artifact, not a drop.

**Four suspects (as scoped in issue #25).**

| # | Suspect | Verdict | Evidence and scope |
|---|---|---|---|
| 1 | Probe/Primary server load | **Ruled out** for Probe CPU/load/steal, Agent cgroup cap, sampled NIC/softnet/qdisc counters (whole-window 31/33; current snapshot only for `cmh`/`mci`), 6h-baseline coincidence and fleet concurrency-as-load; **not testable** for archived Primary load and per-trace/sub-minute softirq state; same-Probe concurrency correlation left open (see sibling finding) | 17,103-trace extract (`/tmp/pmesh_last.csv`) joined to 68,995 `probe_health` rows (`/tmp/pmesh_health.ndjson`; 17,091 joined, 12 missing): `dest_loss` 58.3% at `load1<0.10` vs 57.0% at 0.20–0.50; correlation with `load1` −0.007 and `steal_pct` −0.026; within-Probe differences ≈0. Current snapshots on all 33 Probes: softnet dropped=0, NIC/link errors/drops=0, qdisc dropped/overlimits=0; whole-window counters only on 31/33 (`cmh`/`mci` booted mid-window, last 15.4 h; pre-reboot not testable). `CPUQuota=25%` caps `pingmesh-agent.service`, while traces run over SSH in a separate `session-*.scope`; 167 throttled periods fleet-wide. Periodic baseline is spread ~6.07 h per Pair, no 6-hour sweep. Fleet concurrency is flat within periodic traces (46.8/44.8/41.6/45.7%). Same-Probe concurrency (each trace treated as occupying `[completion−16 s, completion]`, a proxy because start/end are not stored) is not flat: periodic `dest_loss` 27.0% solo vs 51.0% at ≥2, all traces 28.1% vs 61.6%, transition 35.5% vs 67.8%. |
| 2 | Kernel policers / rate limits | **Ruled out** (host-local: ICMP sysctls, `tc`/qdisc/ingress); cloud-side edge policing **not testable** | 33/33 current snapshots: `icmp_ratelimit=1000`, `icmp_ratemask=6168` (echo-reply type 0 outside the mask), `icmp_msgs_per_sec=1000`, `icmp_msgs_burst=50`, IPv6 `icmp.ratelimits=1000`, echo-ignore off; `IcmpOutRateLimitGlobal=0`. 99.98% of `dest_loss` traces are **TCP** traces (9,818 TCP vs 2 ICMP of 9,820; 16,845 TCP and 6 ICMP traces in total, all 6 ICMP manual; automatic traces are TCP-only in `traces.rs`), so ICMP reply rate limits cannot explain them. All 33 current `tc` snapshots: only `fq_codel` (31) or `fq` (2), no classes/filters/ingress qdisc/police/tbf, dropped=0 overlimits=0. Not testable: Vultr/hypervisor edge policing (no provider counters; sustained ~400–440 pps per Probe makes edge policing unlikely), historical `tc` counters on `cmh`/`mci` (booted 2026-12-20 21:33 UTC). |
| 3 | sysctl tunables | **Ruled out** (host-kernel scope); historical sysctl snapshots and first ~19 h on `cmh`/`mci` not testable | 33/33 current snapshots: `icmp_echo_ignore_all=0` (max per-destination ICMP Ping loss 7.25% on `jnb`, no blackout), `rp_filter=2` with `IPReversePathFilter=0` and no martian dmesg, `tcp_syncookies=1` with `SyncookiesSent=0`/`TCPReqQFullDrop=0`, `ListenOverflows=0` (total `ListenDrops=2`), `netdev_max_backlog=1000` with softnet dropped=0, `somaxconn=4096` vs listener backlog 1024, port range 32768–60999 with peak 117 in use (0.41%), `tcp_max_tw_buckets=4096` on 31/33 (`cmh`/`mci` 8192) with `TCPTimeWaitOverflow=0` (peak `tw` 29). Archived `lost_pings` in window: `timeout=1,108,110`, `refused=1,199`, `unreachable=10`, **`local=0`** (legacy blank 1,479,116). Controllers were not sysctl-audited (trace SYNs start on Probes). |
| 4 | Netfilter / conntrack | **Confirmed, narrow:** `nf_conntrack` table-full drops on `itm`/`sea`; **ruled out** as the fleet-wide cause. Historical nft counters **not testable** | 31 Probes `nf_conntrack_max=7680` (`cmh`/`mci` 65536); current count 1,601–4,401 (≤57.3% of 7680; sweep and live snapshot 2026-12-21). Real drops (missed by the initial 4-Probe sample): `itm` **13** and `sea` **7** kernel lines `nf_conntrack: table full, dropping packet` at **2026-12-20 02:49:59–02:50:32 UTC** (33 s), matching `conntrack -S drop=13/7` — 20 packets total; re-verified live again on 2026-12-21. Rules uniform on 33/33: `inet pingmesh`, policy drop, established/related, loopback, ICMP and ICMPv6 unconditional, peer TCP/7070 from `@probes4/@probes6` (32/32 peers = Inventory minus self), Controller SSH, non-peer drop, policy drop; no `limit`/`hashlimit`/`quota`, no `ct state invalid`; ufw/iptables chains empty with ACCEPT; non-peer TCP/7070 counter 7 packets across 6 Probes (`atl` 1, `cmh` 1, `dfw` 1, `mci` 1, `sao` 1, `yto` 2), no-rule-matched policy drop ~20.3k (sweep 1: 20,297) — negligible. The 31 Probes without table-full messages still show 57.9% `dest_loss` (vs 58.3% overall); not the cause. **Not testable:** rules/counters at the trace instants — all 33 Agents restarted 2026-12-21 12:23–12:26 UTC and `firewall::apply` resets nft counters; `conntrack -S` on the 31 Probes without the tool; `cmh`/`mci` logs before 2026-12-20 21:33 UTC. |

**Leading explanation (not one of the four suspects): trace measurement artifact.** Strongly supported and partly
proved: 81.7% of ≥30% last-hop-loss traces have clean same-minute Ping (98.9% periodic); raw reports show ECMP
extra-address lines, repeated hop addresses across TTLs (89.8%), silent hops (~90%), and a destination reply at an
earlier TTL in a skipped extra-address line that `parse_report` drops (17.6% of `dest_loss` raws; 98.6% of the
`sent<10` subset). For the 76.8% with `sent=10` and the destination only at the last parsed hop the mechanism
(per-TTL reply accounting under path-length variation) is still inferred, not proven by an active control; the
raw replay proposed below is the test.

**Real residual loss involving `jnb` (confirmed).** `windows` over the trace window: `jnb`-involved
2,347,293 lost / 32,173,286 sent = **7.296%** loss and 15.3% lossy windows, vs 0.042% and 0.7% for all other
Pairs (92% of all Ping loss in the window involves `jnb`); in the 300-trace high-loss sample, 39/74
`jnb`-involved traces had same/previous-minute Ping loss vs 45/226 for other Pairs. `jnb` also carries
`TCPAbortOnTimeout=8,258` vs median 16. This belongs to the network team, not to a host or repo change.

**New finding for the trace work — sibling traces completing within ±1 s.** A trace with a same-source,
same-destination, other-family trace within ±1 s of its stored `started_at` (which is recorded after mtr
completes, ~16 s after `Start`, so this is **completion-time proximity**, not direct start/end overlap; archive
limits reached: 2 per Probe, 20 in the fleet) shows `dest_loss` **8,481/12,730 = 66.6%** vs
**1,339/4,121 = 32.5%** solo; periodic subset 62.6% vs 29.5%. Within `(source, destination)` periodic pairs with
both arms (499): paired higher in 338, lower in 46, mean difference +0.335; paired higher in 23/24 UTC hours.
Source `load1`/`steal` medians are identical for paired and solo, and 99.2% of periodic paired high-loss traces
have zero Ping loss in the same and previous minute. Mechanism unresolved (sampled source load/steal identical
and snapshot host drops zero); needs the serialized control before being claimed causal.

**Explicit evidence limitations.**

- Stored `hops` is a lossy parse of `raw`: extra-address lines are dropped and `reached` is defined from the last
  parsed hop, so classification is unreliable for ECMP multi-address/multi-TTL replies. `raw` is kept, so old
  traces can be re-classified from raw without re-running `mtr`.
- Ping joins use 60-Ping windows with 1-minute granularity; `started_at` is after mtr completion, so joins are
  approximate (±1 minute; same-minute and previous-minute checked). Trace loss under ~1.7% is invisible to Ping.
- `probe_health` stores one `load1` and one `steal_pct` sample per minute; there is no historical runqueue,
  softirq/ksoftirqd, NIC-ring or socket-buffer series. `cmh`/`mci` rebooted mid-window, so their cumulative
  counters cover only the last 15.4 h; live nft counters reset at each Agent restart, and the 2026-12-21
  12:23–12:26 UTC restart wiped the trace-window counter history.
- No active control was run (read-only session): no `deploy/diagnose-pair`, no replayed `mtr`, no
  firewall-relaxed comparison. The issue's live control bullet is **not satisfied**; archive positive
  controls (`sea→jnb`) are not a substitute and this remains an open acceptance item.
- The archive ends at the snapshot; production has continued (17,209 rows at 13:02 UTC). Nothing here justifies
  tuning Alert thresholds.

**Should host state be stored with each trace? Yes.** Acceptance criterion: record in (or beside) each stored
`traces` row a small JSON snapshot taken at trace time — `nf_conntrack_count`/`nf_conntrack_max`, the `inet
pingmesh` drop counters plus a table-apply generation/time (so resets are visible), current Probe `load1`/steal
(or saturation), softirq/NIC/qdisc drop counters, and the `dmesg` count of conntrack/table-full lines. This is
cheap (hundreds of bytes at a few traces a minute) and closes the attribution gap that left several
historical questions unanswerable. It needs an additive `traces` schema change; because a trace is run by the
Primary and stored in its ClickHouse, not exported by the Agent (ticket 22), **ADR-0005's export-format rule
does not govern this change**. If the Agent trace JSON or an exported stream is changed instead, name that
stream and follow ADR-0005 there. No schema change was made in this session.

**Follow-up tickets — drafts only, not published** (repo convention would be
`.scratch/pingmesh/issues/NN-<slug>.md` with a `Status:` line; the local tracker is at 23, so the
`#26`–`#28` below are placeholders following the GitHub issue sequence).

```markdown
# 26: Raise the conntrack limit on the 31 Probes at 7680

**Status:** ready-for-human

**Why:** Issue #25 found real `nf_conntrack: table full, dropping packet` drops on `itm` (13) and
`sea` (7) — 20 packets over 33 s on 2026-12-20 02:49:59–02:50:32 UTC — with `nf_conntrack_max=7680`.
It is not the cause of the archived trace loss, but it is a real host drop that can recur under bursts
(current occupancy 21–57% of max).

**What to do:** raise `net.netfilter.nf_conntrack_max` (for example 32768, or sized from measured
peak occupancy plus margin) on Probes provisioned at 7680, through the normal deploy path; monitor
`nf_conntrack_count/max`, `conntrack -S` (`drop`, `early_drop`) and dmesg; decide whether new Probes
should get the larger limit by default.

**Validation:** after rollout, `sysctl -n net.netfilter.nf_conntrack_max` on all Probes, and
`conntrack -S` + dmesg on `itm`/`sea` after a loss episode (expect drop=0 and no table-full lines).

**Rollback:** restore the previous value on the affected Probes.
```

```markdown
# 27: A trace must not report destination loss from skipped extra-address replies

**Status:** ready-for-agent

**Why:** Issue #25: `parse_report` (`crates/agent/src/trace.rs`) keeps only `N.|--` lines and drops
mtr's extra-address lines; `reached` and `first_lossy_hop` (`crates/controller/src/traces.rs`) use
only the last parsed hop. 72/410 (17.6%) of sampled `dest_loss` raws put the destination at an
earlier TTL in a skipped extra-address line (72/73 when the last hop `sent<10`), 89.8% repeat a hop
address across TTLs, and 81.7% of high-loss traces have zero same-minute Ping loss (98.9% periodic).

**What to build:** parse and store all addresses per hop (including extra-address lines); compute
destination loss over every reply attributed to the destination across the run and the requested
`count`; stop calling a partial-sample last hop "destination loss"; show "inconclusive" when the
last hop `sent` is below the requested count or the destination appears at several TTLs. Keep `raw`
and add a read-only replay of the stored raw sample comparing old and new classification.

**Validation:** `timeout 900 cargo test -p pingmesh-agent trace`;
`timeout 1800 cargo test -p pingmesh-controller --test traces`;
`timeout 900 cargo test -p pingmesh-controller --test alert_traces`; replay the archived raw sample
read-only and confirm `dest_loss` falls while the `sea→jnb` positive control stays lossy.

**Risk/rollback:** operator-visible verdicts change (fewer loss signals); revert the change; `raw` is
retained so traces can be re-derived.
```

```markdown
# 28: Serialize IPv4 and IPv6 traces for the same Pair and measure the sibling effect

**Status:** ready-for-human

**Why:** Issue #25: traces with a same-source, same-destination, other-family sibling completing
within ±1 s of `started_at` (completion-time proximity, not direct overlap) have `dest_loss` 66.6%
vs 32.5% solo (periodic 62.6% vs 29.5%; paired higher in 338/499 periodic pairs with both arms,
23/24 UTC hours) while source `load1`/`steal` are identical and 99.2% of periodic paired high-loss
traces have clean Ping. Mechanism unknown; not server load.

**What to do:** serialize automatic traces for the same Pair/family siblings (keep the 2-per-Probe
and 20-in-fleet limits for different Pairs), or run a bounded deterministic serialized-vs-paired
experiment before changing any Alerts; compare stored `dest_loss` rate and same-minute Ping
concordance.

**Validation:** add a scheduler test proving same-Pair IPv4/IPv6 traces never overlap and
`timeout 1800 cargo test -p pingmesh-controller --test traces`; run a bounded deterministic
serialized-vs-paired experiment (fixed Pair set and duration) with the predeclared metric that
the paired `dest_loss` gap vs solo closes; no Alert threshold changes.

**Risk/rollback:** transition traces land a few seconds later (still inside the Alert path); revert
scheduler change.
```

**Five possible fixes, ranked by expected effectiveness then implementation difficulty. None is a proven fix and
no Alert threshold is weakened.**

| # | Fix | Difficulty | Expected effect | Justifying evidence / condition | Validation command | Risk / rollback |
|---|---|---|---|---|---|---|
| 1 | Re-classify destination loss from full `raw`/hop data: all addresses (including extra-address lines), all TTLs, full `count`; mark partial-sample or repeated-TTL last hops inconclusive | Medium (Agent parser + Controller verdict/tests + stored hop shape compatibility) | Largest: directly targets the majority signal; expected to remove most of the 58.3% `dest_loss` if the artifact hypothesis holds | Verified: 72/410 `dest_loss` raws have destination at an earlier TTL, all in skipped extra-address lines (72/73 of `sent<10`), 89.8% repeat a hop address, 81.7% same-minute Ping discordance (98.9% periodic). Condition: read-only raw replay shows discordance concentrated in multi-address/repeated-TTL traces and `dest_loss` falls by the predeclared margin while the `sea→jnb` positive control stays lossy | `timeout 900 cargo test -p pingmesh-agent trace`; `timeout 1800 cargo test -p pingmesh-controller --test traces`; `timeout 900 cargo test -p pingmesh-controller --test alert_traces`; add parser tests for extra-address lines/partial `sent`, Controller tests for repeated TTL → inconclusive, old stored `hops` compatibility, `path_hash`/"path changed" and API/webhook readers; read-only replay over `/tmp/pmesh_raw_sample.ndjson` | Verdicts change for operators (fewer "real loss signal"); stored hop shape/schema and downstream `path_hash`/webhook readers may change — keep old rows readable and revert on regression; `raw` is kept so no data is lost |
| 2 | Serialize same-Pair IPv4 and IPv6 automatic traces (keep fleet/Probe limits for different Pairs) | Low (scheduler change) | High if the sibling correlation is causal: the paired subset is ~75% of traces and shows 66.6% vs 32.5% `dest_loss` | 338/499 periodic pairs paired-higher vs 46 lower; uniform over 23/24 hours; identical sampled load/steal; 99.2% paired periodic high-loss traces have clean Ping. Evidence is completion-time proximity (±1 s of `started_at`), not direct overlap. Condition: a bounded deterministic serialized-vs-paired experiment (fixed Pair set and duration, predeclared metric: paired `dest_loss` gap vs solo closes) shows causality before changing scheduling | `timeout 1800 cargo test -p pingmesh-controller --test traces`; add a scheduler test proving same-Pair IPv4/IPv6 traces never overlap; run the bounded experiment and compare `dest_loss` and same-minute Ping concordance | Trace to a Pair lands seconds later during transitions; revert scheduler change |
| 3 | Corroborate a trace's "real loss signal" with the same-minute Pair Ping window; label uncorroborated traces as suspected artifact while keeping `raw` and Ping visible | Low–medium (Controller read of `windows` at verdict/display time) | High for trust and noise even before root cause is fixed: 81.7% of ≥30% last-hop-loss traces have clean same-minute Ping | The archive join; 98.9% periodic. Condition/acceptance: label "uncorroborated / suspected artifact" only when a same-Pair, same-family, same-protocol same-minute `windows` row exists with zero lost (clean) Pings while the trace's last-hop loss is ≥30%; if the window is missing, or the trace is TCP-only/ICMP where the 60-Ping coverage is not comparable, keep the loss signal unchanged and show "unverified"; keep `raw` and Ping visible and never hide the stored loss | `timeout 900 cargo test -p pingmesh-controller --test traces`; add fixture tests for clean same-minute Ping, lossy same-minute Ping, missing window and TCP-only/ICMP trace; `timeout 900 cargo test -p pingmesh-controller --test alerts` | Could under-display a TCP-only or short-lived fault unseen by a 60-Ping window; keep both signals, revert commit |
| 4 | Raise `nf_conntrack_max` on the 31 Probes at 7680 and monitor `conntrack -S`/dmesg | Low (sysctl/deploy work; not done in this read-only session) | Narrow: removes the confirmed 33 s / 20-packet table-full episode on `itm`/`sea` and future bursts; does not explain the 58.3% trace loss | Confirmed suspect 4: dmesg 13/7 lines matching `drop=13/7`; occupancy 21–57% of max leaves headroom but not enough under bursts. Condition: rollout only to the 31 Probes at `nf_conntrack_max=7680` (`cmh`/`mci` already 65536) and decide whether new Probes default higher; predeclared acceptance: all 31 report the new value, `conntrack -S` drop=0 and no new dmesg table-full lines on `itm`/`sea` over an observation period (e.g. 7 days or first recurrence) | After rollout, read-only `sysctl -n net.netfilter.nf_conntrack_max` on all 31 Probes and any new Probe; `conntrack -S` and dmesg table-full count on `itm`/`sea` after an episode; rollback trigger any new table-full line or kernel-memory pressure | More kernel memory for the table; restore the previous 7680 to roll back |
| 5 | Record host state with each stored trace (conntrack count/max, nft drop counters + apply generation, load/steal, softirq/NIC/qdisc drops, dmesg count) | Medium (Controller snapshot into additive `traces` columns + schema migration/tests; or Agent trace JSON if chosen; no Agent export stream involved) | None immediately; makes the next episode attributable after the fact (the issue's host-state decision) | Historical nft counters were erased by the 2026-12-21 12:23–12:26 UTC Agent restarts; `probe_health` is 1-minute `load1`/`steal_pct` only; `cmh`/`mci` rebooted mid-window. Condition: decide first where the fields live — Controller-written `traces` columns (no ADR-0005 export-format change: a trace is not exported by the Agent, per ticket 22) or an Agent trace JSON/exported stream change (then follow ADR-0005 and name the stream) | Additive schema migration/rollback test on ClickHouse (old `traces` rows still read), size/retention estimate check, unit tests for the new fields and `timeout 1800 cargo test -p pingmesh-controller --test traces`; on a deployed build confirm a stored trace carries the snapshot | Schema compatibility and row size/90-day retention; guard additive migration and rollback by reverting; ADR-0005 applies only if an exported Agent stream changes |

Notes: no host-local sysctl, `tc`/qdisc, nftables or Alert-threshold change is justified for suspects 1–3. Fixes 1
and 2 target the generation of the dominant trace artifact; fix 3 limits its display; fix 4 targets the confirmed
narrow host drop; fix 5 is for future attribution. Separately, the `jnb` real path loss is operational work for
the network team, not a code change.

**Acceptance against issue #25.** Recorded here: each of the four suspects (ruled out, confirmed or not
testable, with evidence), the host-state decision, and the result appended to item 1. Still open, outside this
read-only session: (1) publish the three follow-up drafts in the issue tracker and update issue #25's
triage/comment (no local `.scratch` issue file and no GitHub issue, label or comment was created or edited);
(2) run the live control issue #25 asks for (`deploy/diagnose-pair` with firewall/limits relaxed, or an `mtr`
from an idle Probe) — archive positive controls do not satisfy it. No production fix was implemented.

## Pair birth: a new peer is left alone for two minutes

A Probe's firewall drops TCP from any sender that is not in its peer list (ICMP is accepted from anywhere). Controllers push peer lists to Probes one at a time, so when a Probe is added, or a Probe's address changes after a Rebuild, there is a gap in which some Probes already ping a Probe that does not have them in its list yet. Those first TCP Pings are dropped by the rollout, not by the path, and in a 15-Window span a few minutes of them are enough to put a Pair over the limit.

The Agent now waits 120 seconds (`PEER_WARMUP`) before its first Ping to a peer that is new to it: a peer, or a peer address, that its previous config did not have, and every peer of the first config of an Agent that started with no config. An Agent restarting on its stored config pings at once, so upgrades do not leave a gap. The Pair shows no data for the first two minutes, which is the truth. Pushing is one Probe after another, so a fleet of about 30 Probes should be done inside 120 s (not measured on production); if a push takes longer, the "not a peer" firewall counter below rises and shows it.

## Procedure for a live session

Run these from a Controller (only Controllers may SSH to Probes).

1. **Which scope?** In the Matrix, is the red limited to one Probe's row and column (host artifact likely), a region, or scattered Pairs (path)? `GET /api/matrix` and the Pair page give the 15-minute loss figure per cell.
   - **Coincidence query.** On a Controller: `pingmesh controller loss-coincidence --config /etc/pingmesh/controller.toml --since 6h --min-peers 3` (or `GET /api/coincidence?since=6h&min_peers=3`). *Host bursts* are seconds in which one source lost Pings to at least N different destinations: independent path faults do not line up, a stalled Probe does. *Protocol pairs* are Pairs that lost a TCP and an ICMP Ping in the same second: a shared path (or host) fault, not a quirk of one protocol. The raw SQL, for `clickhouse-client`:
     ```sql
     SELECT source, toStartOfSecond(sent_at) AS at, uniqExact(destination) AS destinations,
            count() AS lost, groupUniqArray(cause) AS causes
     FROM lost_pings FINAL WHERE sent_at > now() - INTERVAL 6 HOUR
     GROUP BY source, at HAVING destinations >= 3 ORDER BY at DESC;
     ```
2. **Measure the Pair both ways with a long wait:** `deploy/diagnose-pair pingmesh-deploy SRC DST --count 300 --install-mtr`. Read the table in the README: `answered LATE` above 0 means a slow path, `NEVER answered` above 0 means a drop. Repeat at the time of day the Alerts fire.
3. **On the source Probe, rule out the host:**
   - `sysctl net.netfilter.nf_conntrack_count net.netfilter.nf_conntrack_max`, and `dmesg | grep -i conntrack` for "table full, dropping packet".
   - `nft list table inet pingmesh` shows three counters. The peer-accept rule (`tcp dport 7070 ip saddr @probes4 counter accept`) counts SYNs from known peers. The "Agent port from a sender that is not a peer: dropped" counter rising during a loss episode, with sources that are Agent peers, means the peer list lags behind the fleet. The final "no rule matched: dropped by policy" counter counts everything else. Sample twice a minute apart and compare.
   - `ss -s`, CPU steal (`top`, `mpstat`) and the Agent's own log for `dropped a late Ping result`.
4. **Compare families and directions.** Loss in IPv4 but not IPv6 on the same Pair points at the path or a v4-only rule. Loss only src to dst is a one-way path problem.
5. **Check the same Pair from a third Probe** to a common destination to see whether the fault follows the source, the destination or the path.
6. **Read the cause of each lost Ping.** Every lost-Ping record carries a `cause` (Pair page "Cause" column and `/api/pair`): `timeout` (nothing came back in 900 ms: a drop on the path or at the peer's firewall), `refused` (the peer host answered with a reset: the peer's Agent was not listening), `unreachable` (an ICMP error came from the path) and `local` (this Probe could not send: a host problem). Many `local` or `refused` rows are not path loss. Records from older Agents have no cause.
7. **If it is real path loss**, hand the `mtr` output and the lost-Ping timestamps to the network team. If it is a host artifact, fix the host (conntrack limit, nft peer list) and expect the Alerts to stop.

## Decision

- Alerts keep their meaning: 1% sustained loss is a fault worth hearing about. The threshold fix (ADR-0008) and the Agent fix are shipped.
- Root cause analysis stays a live task, using the procedure above. Do not tune thresholds further to silence Pairs before step 3 is done.
- Ticket 22 provides the missing history (traces on Transition, both directions, `mtr --report`), so a future episode can be diagnosed after the fact.

## Consequences

- A session started later does not repeat the code review; it begins at "Still open".
- If the live work finds a host cause, record it here (or in a new ADR) with the fix, so the 10% case is closed or discarded for the record.

## Decision after issue #32 — how traces report final-hop loss

Issue #32 turned the trace-accounting part of this record into a code change, with an explicit
owner constraint: high loss must never be relabelled a "suspected measurement artifact".

- **Partial or multi-TTL destination samples are inconclusive, not artifacts.** A trace whose last
  hop has fewer probes than requested, whose destination answered at more than one TTL (main or
  extra-address line), whose destination answered only before the last hop, or whose last hop has
  several responders is reported as "Inconclusive" with no loss figure, no `loss_starts_at_hop`,
  and no claim that every probe answered. It is not labelled a measurement artifact, and Ping
  corroboration is not used to dismiss it.
- **Complete, unambiguous final-hop loss stays real loss**, including high loss (e.g. 80%) and
  even when same-minute Ping was clean. The trace verdict is a trace-accounting verdict; Ping and
  STAMP remain separate evidence views.
- **Fix #1 was implemented** (store every responding address per hop, `requested_count` and
  `destination_addr` additively, reclassify old rows from kept `raw` without rewriting them;
  `path_hash`/`path_changed` unchanged and extra addresses excluded from the hash).
- **Fix #3 (Ping-corroborated "suspected artifact" label) is rejected** under the owner
  requirement and must not be implemented.
- **Fix #2's same-Pair-only serialization is superseded by per-source automatic serialization**:
  at most one automatic `mtr` per source Probe across all destinations, families and protocols,
  queued/retried rather than dropped. Issue #32's target overlapped another trace from the same
  source to a *different* destination, and the sibling evidence here was completion-time proximity,
  not a controlled causal experiment; the conservative choice is recorded in ADR-0010. No
  `count` increase and no Alert threshold change are part of this work.
- **New traces measure whole-run destination loss separately.** A second fixed-TTL raw mtr run
  (`-f 30 -m 30`) gives every requested sequence enough TTL to reach the peer. Its per-sequence
  answered/no-reply/late outcomes, stored additively as `dest_probe`, override the path report's
  per-TTL percentage for final-host loss. The archived 1797910660 report remains inconclusive
  because those outcomes were not recorded; its 12.5% is only TTL-16 diagnostics.

## Issue #25 follow-up — host-state capture and ban on active control here

This section appends to the record above without changing its history. It covers the repository
work that remained after issue #32 implemented the trace-accounting and serialization fixes.

**Audit of the existing fixes.** The issue #32 changes are present on `main` and were re-checked in
the code and tests: the shared parser keeps every responding address per hop including extra-address
lines; `requested_count` and `destination_addr` are additive columns; new traces carry the fixed-TTL
`dest_probe`; partial, multi-TTL and ambiguous destination samples are labelled "Inconclusive"; a
complete final-hop loss (including 80%) remains "a real loss signal"; and automatic traces from one
source Probe are serialized by the scheduler. Fix #3 (a Ping-corroborated "suspected artifact" label)
remains rejected. These fixes do not weaken any Alert threshold and do not change the `jnb` residual
real path loss.

**Follow-up #26 (conntrack limit) in the repository.** The Probe tuning work shipped after the
read-only session already defaults `net.netfilter.nf_conntrack_max = 65536` and the conntrack
timeouts/backlog in `deploy/probe-tuning.sh` and `crates/controller/src/fleet.rs`. The four-suspect
table above is unchanged: suspect 4 was confirmed narrowly on `itm`/`sea` at the old 7680 limit; the
repository now provisions the higher limit, but live fleet rollout/verification is outside this
worktree session and was not performed here.

**Fix #5 — record host state with every stored trace (implemented).** The Controller now captures a
bounded, read-only Probe snapshot immediately after each trace's `mtr` run and stores its JSON in the
new additive `traces.host_state` column (`String DEFAULT ''`). Old rows read with `host_state = ''`
and expose no field; rows stored before the migration still classify from their kept `raw`. The
snapshot contains `nf_conntrack_count`/`nf_conntrack_max`, `load1` and a short-sample `steal_pct`,
`inet pingmesh` counter values (peer accept and drop/policy counters), `nft_present`,
`nft_table_handle`, the Agent's monotonic `firewall_generation`/`firewall_applied_at` marker
(`firewall-applied` in the Probe's state dir, written whenever the Agent applies or removes its
firewall), softnet/NIC/qdisc drop and error counters, and `dmesg_table_full`. Missing files or tools
are recorded as absent, never as zero; capture failure never discards the trace, and the trace's
verdict/raw data are untouched. The stored JSON is capped at 4096 bytes and at most 16 nft counters;
The Probe script's output is parsed under a 64 KiB bound. The trace is run by the Primary and is not an
Agent export stream, so ADR-0005 does not apply. This closes the attribution gap recorded above;
it does not change the historical suspect verdicts or Alert thresholds.

**Still open — active control not testable in this worktree session.** The issue's live control
(`deploy/diagnose-pair` with firewall/limits relaxed, or a bounded active `mtr` from an idle Probe)
could not be run here. Exact blocker: this host has no `pingmesh-deploy` directory (therefore no
`inventory.csv`, installed Controller target or Probe addresses), no `/etc/pingmesh`, and no
production deployment configuration in the worktree; only local SSH key files exist, with no target
to reach, so no bounded active `mtr`/`deploy/diagnose-pair` command can be issued. The archive
positive controls remain a substitute for the code fixes, not for the unresolved live control. No
firewall, sysctl, tuning, deployment, release or Alert configuration was changed.

## Issue #25 live validation — 22 December 2026

The open control above was subsequently completed from the main checkout's existing deployment
inventory, using the exact host-state script at reviewed commit `2ef6626`. This was bounded active
measurement only: no firewall, sysctl, tuning, deployment, release or Alert configuration changed.

**Fleet host-state and conntrack validation.** The exact script was streamed over the real
non-interactive Controller-to-Probe SSH path to all 33 Probes and exited successfully on all 33.
Every Probe was x86_64, had `mtr`, readable `dmesg` and an `inet pingmesh` table, reported
`nf_conntrack_max = 65536`, used a root qdisc other than `mq`, and reported zero qdisc drops. The
non-interactive PATH found `tc`, `dmesg`, `nft` and `mtr`. End-to-end time including both SSH hops
was median 2.236 s and maximum 7.604 s; every remote script itself returned success within its
deadline. The `firewall-applied` generation was absent on all 33 because the deployed v0.3.2 Agents
predate this branch's marker; production marker validation therefore remains a rollout check, not a
failure of the script. Opus 5.6 independently ran the marker lifecycle and the Linux Agent and
Controller suites at `2ef6626`.

**Active idle-Probe control.** Immediately before the control, `sea` had `load1 = 0.15` and `jnb`
had `load1 = 0.00`, both with 0% sampled steal. The command was:

```sh
timeout 600 deploy/diagnose-pair pingmesh-deploy sea jnb --count 300 --family 4
```

Both directions answered **300/300 TCP handshakes within 900 ms**, with zero late and zero
unanswered connections; both ICMP controls also had **0/300 loss**. During that same clean control,
TCP `mtr` reported **47% loss at the `sea -> jnb` destination** and the reverse report had a partial
last-hop sample (`Snt = 47` rather than 100). This directly reproduces the mtr per-TTL/accounting
artifact on otherwise idle hosts without relaxing the firewall. It does not reclassify all loss as
an artifact or erase the separately recorded real residual path loss involving `jnb`.

Post-trace snapshots on `sea` and `jnb` showed zero softnet, NIC and qdisc drops. The conntrack
counts were 4,355 and 4,185 respectively out of 65,536; `sea`'s historical dmesg table-full count
was unchanged at 7 and `jnb`'s remained 0, so the control caused no new table-full event. Their
post-control loads were 0.02 and 0.14, again with 0% sampled steal.

**Real production snapshot shape and retention bound.** All 33 raw snapshots were parsed and encoded
by the branch's actual `parse_host_state_output`/`encode_host_state` functions. The encoded JSON
was 676–680 bytes per Probe (average 677.2 bytes), comfortably below the 4096-byte cap. The Primary
recorded 15,150 traces on 22 December; using that observed rate for 90 days gives 1,363,500 rows,
**0.923 GB uncompressed at the measured average**, and a hard per-row-cap upper bound of **5.585 GB
uncompressed**. These are additive storage projections before ClickHouse compression, not a claim
that production already contains the new column.

**x86_64 release artifact.** The reviewed tree built with
`cargo zigbuild --release --locked --target x86_64-unknown-linux-musl -p pingmesh`. The result was
a statically linked x86-64 ELF, SHA-256
`0f6c5b1787d79bcb3314b765457c22480c8a2ea9d4e7ad59d14e9e188e9b8a38`, and
`pingmesh agent version` ran successfully in a linux/amd64 Debian 12 container and reported
`pingmesh 0.3.2 (export format 2)`.

The remaining deployment-bound check is narrow: after this branch goes through the normal merge,
version and rollout process, confirm that a newly stored production trace contains `host_state` and
that the upgraded Agent writes `firewall-applied`. No unreleased binary was installed during this
validation.

**Protocol decision after the control.** The TCP reports above are retained as historical evidence
only. The owner subsequently chose standard ICMP `mtr` for all new automatic, manual and vendor
diagnostic reports; ADR-0010 records the current ICMP-only behavior.
