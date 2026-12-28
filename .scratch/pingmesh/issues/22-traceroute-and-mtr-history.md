# 22: Historical traceroute and mtr

**Status:** resolved, with the limits under "Not verified" (owner's decisions are under Decisions)

**Why:** Pingmesh says *that* a Pair is degraded and since when. The next thing an engineer asks is
*where* on the path, and *did the path change*. Today that is a hand-run `mtr` after the fault may be
gone. The spec put traceroute out of scope ("the Agent's command interface only reserves room for it",
spec Out of Scope; ADR-0002 notes the SSH command channel it would use), so it is not built. This ticket
moves it into scope. Until it lands, `deploy/diagnose-pair` gives an on-demand measurement with mtr.

**What to build (slices, each shippable):**

1. **On-demand trace, stored.** `pingmesh agent trace --addr A --family 4|6 --proto tcp|icmp [--port 7070] [--count N]`
   runs `mtr --report` (text, parsed by the Agent into JSON; TCP SYN to the peer Agent's port so it follows the same ECMP flow class as the
   TCP Pings; ICMP as the second view) and prints one JSON document. The Primary runs it on the source
   Probe over the existing SSH channel and stores the result. A "Trace now" button on the Pair page
   (both directions, both families) and `pingmesh controller trace --src X --dst Y`.
   `mtr-tiny` is installed by cloud-init on new Probes and by the Agent installer on existing ones.
2. **Automatic trace on a Transition.** The Primary's Transition recorder (ticket 10) already sees a
   Pair going Healthy to Degraded/Unreachable. On entering red or Unreachable it traces that Pair in
   both directions and both families. Limits so a mass event cannot flood the fleet: one trace per
   Pair per 10 minutes, at most 2 running per Probe, at most 20 in the fleet at once, and a mass-loss
   Alert (more than half the Probes) triggers none.
3. **Periodic baseline traces and path-change markers.** Every Pair is traced about every 6 hours
   (spread out, about 1 trace per 10 s across a 32-Probe fleet), so a bad trace can be compared with a
   good one. Each trace stores a *path hash* (the hop addresses with the last hop and unanswering
   hops ignored); the Pair timeline marks "path changed" where the hash differs from the previous
   trace. This is the piece that answers "was it a route change?".
4. **Where people look.** A "Traces" section on the Pair page: a list (time, why it ran, path hash, hop
   count) and a hop table (TTL, address, loss %, last/avg/worst, with the first hop that loses packets
   highlighted and a caveat that routers rate-limit their own ICMP replies, so loss shown only on a
   middle hop that does not continue to the end is usually harmless). The Slack/webhook message for
   a Pair Alert links to the newest trace.

**Storage:** one ClickHouse table on the Primary (`traces`: time, src, dst, family, protocol, reason,
path_hash, the hops as JSON), 90 day TTL like the Windows. About 2 KB a trace: roughly 1.5 GB for 90 days at
the periodic rate. Primary-only like Transitions and Alerts (ADR-0003): the other Controller's UI has no
traces; say so on its page.

**Design notes:**
- Agent safety (ticket 06) applies: traces are run by the Agent binary, rate-limited by the same gate
  as Pings, killed after a deadline, and never run when the Probe is Host-suspect.
- Firewall (ADR-0006): nothing to open. The Probe's rules already accept ICMP and ICMPv6, which carries
  the TTL-exceeded replies, and outgoing traffic is not filtered.
- No reverse DNS, no ASN lookup in the first version (both need outside services). Addresses only; an
  ASN column can follow from a local prefix table.
- Export format: a trace is not exported by the Agent; the Controller runs the command and keeps the
  output, so no format version bump (ADR-0005).

**Out of scope:** per-flow ECMP exploration (Paris traceroute across many source ports), traces to
addresses outside the Mesh, and continuous per-hop probing.

**Decisions (owner):**
- Use the standard `mtr --report` (package `mtr-tiny` on every Probe); no tracer written into the Agent.
- Trace **both directions** on every Transition and on-demand trace.
- Retention and the periodic cadence were not answered, so the proposals stand: 90 days like the Windows,
  and a baseline trace about every 6 hours. Both are config values, so they can change later.

**Blocked by:** None (tickets 10, 12, 15 and 20 are done).

**Built:** all four slices. Agent: `pingmesh agent trace` (`crates/agent/src/trace.rs`). Controller:
`traces.rs` (store, limits, queue, periodic and Transition triggers, path hash), `traces_html.rs` (Pair
page section, `GET /api/traces`, `POST /trace`), `pingmesh controller trace`, `[traces]` config,
`deploy/install-mtr`, mtr-tiny in both cloud-inits. Alerts carry the newest traces: ticket 23.

**Not verified:**
- Nothing has run against a real `mtr` on a Probe: the Agent tests use a stub mtr, the parser is tested on
  sample output in mtr's documented format. Check one real trace first (Pair page, "Trace now"), and that
  `mtr --report --report-wide -n --tcp --port 7070` is accepted by the mtr-tiny of your image.
- `pingmesh controller trace` (the CLI) is tested only through the function it calls.
- A Pair that goes yellow then red later has no Transition, so no automatic trace (the periodic one and
  "Trace now" still work).
- The "mass event" rule is approximate: no automatic traces when more than half the Probes are in this
  round's red Pairs.
- The Agent kills mtr after 90 s but does not use the Ping gate (ticket 06): the Controller's limits
  (2 a Probe, 20 in the fleet) are what bound the load.
