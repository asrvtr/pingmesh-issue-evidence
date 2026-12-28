# 08: Pair drill-down and lost Pings

**What to build:**
- Agents export a record for every lost Ping: time, destination, family, protocol and source port. These are stored in ClickHouse.
- Clicking a Matrix cell opens a Pair side panel (visual reference: Matrix view A of the prototype on branch `prototype/pingmesh-ui-concepts`) showing:
  - RTT and loss over time for each protocol, with the Baseline drawn over them;
  - the reverse Pair (B→A) alongside;
  - a link to the same Pair in the other Mesh;
  - recent lost Pings with their source ports, so loss that hits only certain flows (black-holes) is visible.

**Blocked by:** 03 (Baseline and Degraded colouring), 04 (ICMP Pings and protocol toggle), 05 (IPv6 Mesh).

**Status:** resolved

- [x] Loss injected by netem shows up as lost-Ping records with distinct source ports.
- [x] A netem filter that drops only some source ports produces lost-Ping records concentrated on those ports, visible on the Pair page.
- [x] The Pair page shows history for every protocol present, with the Baseline.
- [x] The Pair page shows the reverse Pair and links to the other Mesh.
- [x] The Pair page data is also available as JSON.

## Answer

**Agent (Seam 1):** every lost Ping becomes a record in the Window.
- **Test:** `crates/agent/tests/black_box.rs::lost_pings_are_exported_with_their_time_and_source_port`.
  - ams→fra loses 30% of Pings at random. The test checks one record per lost Ping (`sent - answered`), each timed inside its Window, with varied TCP source ports, and an ICMP echo id on every ICMP record.
  - ams→lhr black-holes TCP source ports 32768-46383. Every lost record's port is in that range, about half the Pings still get through, and ICMP is untouched.
  - As in earlier tickets, the impairment is nftables, not netem. testkit gained `Impairment::LosePings(pct)` (`numgen random`, drops TCP SYNs and ICMP echo requests) and `Impairment::DropTcpSourcePorts(from, to)`.
- **TCP Ping:** moved to the new `crates/agent/src/tcp.rs`. It is a socket2 non-blocking connect, so the kernel still picks the port at connect time, as before. The source port is read with getsockname, then the handshake is awaited with tokio. `run.rs` lost its `tcp_ping` and now calls `tcp::ping`.
- **ICMP:** `icmp::ping` also returns the echo identifier. On a datagram socket that is the kernel's per-socket id, read back after sending. On a raw socket it is the Agent's process id (constant). That id is what `src_port` holds for ICMP records.
- **Aggregator:** `PingResult` has two new fields, `sent_at_ms` and `src_port`. Ticket 07's Payload pinger must fill them (Payload: the handshake's source port).
- **Port variety:** the kernel picks ports at random from about 14,000 even ports. Two lost Pings in a minute can therefore share a port by chance, so the test checks that ports vary (at least 3/4 distinct), not that they are all distinct.

**Contract:** `Window.lost_pings: Vec<LostPing>` (`at_ms`, `dst`, `family`, `protocol`, `src_port: Option<u16>`). It is `#[serde(default, skip_serializing_if = "Vec::is_empty")]`, sorted by time.
- **`FORMAT_VERSION` stays 1.** The field is additive in both directions. A new Controller reads old Windows as having no records. An old Controller ignores the field, because no export type denies unknown fields. Nothing is deployed either.
- A bump would only make Controllers of the previous version reject new Agents.
- Unit test: `lost_ping_records_are_optional_in_both_directions` in `crates/export`.

**Controller (Seam 2), `crates/controller/src/pair.rs` and `pair_html.rs`:**
- **Storage:** table `lost_pings (source, destination, family, protocol, sent_at DateTime64(3), source_port Nullable(UInt16))`. It is a ReplacingMergeTree keyed by Pair, Mesh, protocol and `sent_at`, so a redelivered Window stores each record once. Its TTL is 90 days, which ticket 11's retention test now checks. Records are written in `collect_probe` before the cursor moves.
- **Endpoints:**
  - `GET /api/pair?src&dst[&family&protocol&window|at]` returns `PairView`, documented in the `pair.rs` module docs.
  - `GET /pair?...` is the Matrix page with the side panel open.
  - Both respect a past Window via `Controller::shown_window`, and the panel's links keep it.
  - An unknown Probe or `src == dst` gives 404.
- **`PairView`:**
  - `history`: 120 Windows, 2 h.
  - `forward` and `reverse`, each with:
    - `cell`: exactly the Matrix cell, via `matrix_at`;
    - `protocols`: every protocol present, each with its Baseline as of the Window (from `history::merged_histograms`, so the same as the Matrix) and per-Window `stale`, `sent`, `answered`, `loss_pct` and `p50_ms`;
    - `lost_pings`: `total`, plus the newest 100 records, newest first.
  - `other_mesh`: the cell state in the other Mesh (`not_applicable` when a Probe has no address there) and its URL.
- **HTML:**
  - Every Matrix cell except the diagonal wraps its content in `<a class="open" href="/pair?...">`. No JS: the panel opens through a link.
  - `html::render_matrix_page_with(..., side)` adds a `with-side` grid. The selected cell gets the `sel` class and `aria-current`. The Mesh and protocol switches stay on the Pair.
  - The panel (`<aside class="side">`) has:
    - the state chip and p50 / Baseline / Drift / Loss tiles;
    - Swap direction, Same Pair in IPv6/IPv4 (with that Mesh's state in words) and Close links;
    - for each direction, one SVG chart per protocol: p50 line, dashed Baseline, loss bars and hatched Stale Windows, with a caption stating the numbers;
    - a lost-Ping table (time, protocol, source port or echo id), with a summary such as "TCP 3 over 3 source ports".
  - The CSS is appended to `theme.css`.
- **Tests:** `crates/controller/tests/pair.rs`:
  - `recent_lost_pings_show_on_the_pair_page_with_their_source_ports`;
  - `the_pair_page_shows_history_for_every_protocol_against_its_baseline` (it also covers a past Window);
  - `the_pair_page_shows_the_reverse_pair_and_links_to_the_other_mesh` (it also covers cell links, the selected cell and 404s).

**Notes for later tickets:**
- 09 can add both Probes' health to `PairView` and the panel. Transitions for the Pair (spec story 24) are not shown yet. They can read `transitions FINAL` filtered on the Pair.
- **Cost:** a Pair page computes two Matrices (this Mesh and the other) plus one Baseline merge per protocol present. That is fine at test scale.
- Lost-Ping volume is bounded by the Ping caps: at most one record per Ping, so at most 60,000 per Window per Agent at the 1,000 Pings/s cap.

### After merging tickets 07, 12 and 13

- **Payload Pings:** `payload_ping` (ticket 07) now runs its handshake through `tcp::connect`. A lost Payload Ping is recorded with the handshake's source port. `payload_pings_catch_a_large_packet_drop_that_tcp_and_icmp_pings_miss` checks that every lost Payload Ping has a record with a port and a time inside its Window.
- **Window navigation:** the bar keeps the open panel. Its step links and its "Go to" form (which gains hidden `src`/`dst` fields) go to `/pair?...`. `navigation::render` gained a `pair` argument. `the_pair_page_shows_the_reverse_pair_and_links_to_the_other_mesh` checks this.
