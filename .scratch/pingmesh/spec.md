# Pingmesh: always-on latency and loss mesh between Vultr Metros

Status: ready-for-agent

Vocabulary follows `GLOSSARY.md`. Respects ADR-0001 (one Probe per Metro), ADR-0002 (long-running Agent, pulled over SSH), ADR-0003 (two independent Controllers, Primary chosen by hand) and ADR-0004 (colour by drift from Baseline). Inspired by Guo et al., *Pingmesh*, SIGCOMM 2015.

## Problem Statement

Network operations at Vultr have no always-on, any-to-any view of how the network between Metros is behaving. When a customer or service reports a "network problem" between two locations, an engineer has to log in to machines and run ping and traceroute by hand. By then the source/destination pair may be unknown, the fault may have cleared, or it may affect only some flows, one direction or one address family. There is no history to compare with, so nobody can say whether 140 ms from Tokyo to Frankfurt is normal today. There is also no quick way to prove that the network is *not* at fault. Problems that hit only IPv6, only large packets (path-MTU black-holes), only one direction, or only certain flows can go unnoticed until customers complain. And when a Pair does lose packets, nothing says which way they went missing, or how much of the round-trip time was the far machine answering rather than the network carrying.

## Solution

Every Vultr Metro gets one Probe: a small VM running an Agent that pings every other Probe all the time. It sends TCP, ICMP and STAMP Pings once a second, over both IPv4 and IPv6, plus slower Payload Pings. The Agent summarises its results into one-minute Windows and keeps them locally.

Two Controllers in different Metros each pull every Agent's Windows over SSH into their own ClickHouse. Each serves an internal web page showing one Matrix per Mesh: rows are source Probes, columns are destination Probes. Every cell shows the Pair's current latency, coloured by how far it has drifted from that Pair's own Baseline and by loss. Each cell is in one of four states: Healthy, Degraded, Unreachable or Stale.

An operator can see at a glance whether the network is healthy, which Probe or Pair is affected, in which direction and address family, and since when. Clicking a cell gives the history and the evidence. The Primary Controller also creates the Probes through the Vultr API, keeps their firewall rules current, and records every Transition, ready for later alerting and automatic traceroute.

## User Stories

### Seeing the Matrix

1. As a network operator, I want one Matrix per Mesh (IPv4 and IPv6), so that I can see at a glance whether the network between all Metros is healthy.
2. As a network operator, I want Matrix rows to be source Probes and columns destination Probes, so that I can tell which direction of a Pair is affected.
3. As a network operator, I want each cell to show the Pair's current p50 RTT, so that I see the actual number, not just a colour.
4. As a network operator, I want cells coloured by drift from the Pair's own Baseline plus loss, so that colour means "something changed" whether the Metros are 1 ms or 300 ms apart.
5. As a network operator, I want Healthy, Degraded (yellow/red), Unreachable and Stale shown differently, so that I never mistake a Controller-side data gap for a network outage.
6. As a network operator, I want the Matrix coloured by TCP by default, so that what I see matches what customer traffic experiences.
7. As a network operator, I want a toggle to colour the Matrix by ICMP instead, so that I can compare against what classic ping tools would show.
7a. As a network operator, I want a STAMP view in the same toggle, so that I can see a latency that excludes the far Probe's own handling time.
8. As a network operator, I want the Matrix to show the latest complete Window by default, so that I always see the current state.
9. As a network operator, I want to pick any past Window, so that I can look at what the network looked like during an incident.
10. As a network operator, I want a whole row and column to stand out when one Probe is affected, so that I can recognise a "sick Metro" pattern immediately.
11. As a network operator, I want a Stale source Probe to grey out only its row while its column still shows other Probes' Pings to it, so that I still learn whether that Metro is reachable.
12. As a network operator, I want a Host-suspect icon on a Probe's row and column when its CPU steal is high, so that I treat its readings with suspicion without them being hidden.
12a. As a network operator, I want a Clock-suspect icon on a Probe whose clock has drifted, so that I distrust its one-way delays while still trusting its round-trip and loss readings.
13. As a network operator, I want Metros listed in a consistent order (e.g. grouped by continent), so that regional patterns form visible blocks.
14. As a network operator, I want the page to refresh by itself each Window, so that I can leave it open on a wall screen.
15. As a network operator, I want to open either Controller's Matrix, so that I still have a view when one Controller or its Metro is in trouble.
15a. As a network operator, I want a Triage view that groups non-Healthy Pairs into Problems, worst first, so that a sick Metro shows as one Problem, not 60 red cells.
15b. As a network operator, I want each Problem to show a timeline of the last hour, so that I can see when it started and whether it's intermittent.
15c. As a network operator, I want a Map view with arcs from one Metro coloured by Pair state, so that I can see geographically where a Metro's trouble lies.
15d. As a Vultr employee, I want the UI in the Vultr theme (white on dark blue, VULTR wordmark or logo), so that it looks like a Vultr tool.

### Investigating a Pair

16. As a network engineer, I want to click a cell and see that Pair's TCP, ICMP and Payload Ping RTT and loss over time, so that I can see when and how the problem started.
17. As a network engineer, I want the Pair's Baseline drawn on that history, so that I can see how far it has drifted.
18. As a network engineer, I want to see the reverse Pair (B→A) next to A→B, so that I can tell whether a problem is one-way.
19. As a network engineer, I want to see the same Pair in the other Mesh, so that I can tell whether a problem affects only IPv4 or only IPv6.
20. As a network engineer, I want to see recent lost Pings with their source ports, so that I can tell whether loss is random or affects only particular flows (a black-hole).
21. As a network engineer, I want to see Payload Ping results separately, so that I can spot faults that only hit large packets, such as path-MTU black-holes.
21a. As a network engineer, I want a Pair's latency measured with the far Probe's handling time taken out, so that a busy peer is never mistaken for a slow network.
21b. As a network engineer, I want a Pair's delay shown separately for each direction, so that I can say which way is slow rather than only that the round trip is.
21c. As a network engineer, I want each lost Ping marked Forward or Reverse where that can be told, so that I know which direction is dropping packets.
21d. As a network engineer, I want the one-way numbers withheld and explained when the two Probes' clocks cannot support them, so that I never act on a figure the measurement cannot justify.
21e. As a network engineer, I want one-way delay *variation* to stay available even when the absolute figure is withheld, so that I can still see when a direction changed.
22. As a network engineer, I want to see both Probes' health (CPU steal, load, clock offset) for the selected period, so that I can rule out the hosts before blaming the network.
23. As a network engineer, I want Rebuilds marked on the timeline, so that I can explain a sudden change in latency.
24. As a network engineer, I want to see Transitions for the Pair, so that I know exactly which Windows it entered and left each state.
25. As a network engineer, I want to query the raw data in ClickHouse directly, so that I can do ad-hoc analysis beyond what the UI offers.

### Answering "is it the network?"

26. As a network operator responding to a customer complaint, I want to look up the Pair between the customer's Metros for a past period, so that I can confirm or rule out the network with evidence.
27. As a network operator, I want an all-Healthy Matrix to be trustworthy, so that "the Matrix is green" is enough to send an incident elsewhere.
28. As a network operator, I want 90 days of one-minute data, so that I can review incidents from the past quarter in detail.
29. As a network planner, I want two years of hourly data, so that I can see long-term latency trends between Metros.

### Probe fleet management

30. As a platform engineer, I want to list the wanted Metros in configuration, so that the Primary creates a Probe in each one without manual VM work.
31. As a platform engineer, I want the Primary to create missing Probes through the Vultr API on the smallest plan available in each Metro, so that adding a Metro to the mesh is a config change even though plan availability varies by site.
32. As a platform engineer, I want new Probes bootstrapped with the Controllers' SSH key through cloud-init and the Agent installed automatically, so that a new Probe joins the Mesh without hands-on steps.
33. As a platform engineer, I want the Primary never to delete a Probe unless I run an explicit command, so that a config mistake can't wipe out the fleet.
34. As a platform engineer, I want to Rebuild a Probe and keep its Metro's history, so that replacing a broken VM doesn't break continuity.
35. As a platform engineer, I want a Rebuild to reset that Probe's Baselines, with only loss able to make its Pairs Degraded during the first 24 h, so that a new route doesn't raise false latency alarms.
36. As a platform engineer, I want a Probe list showing Metro, IPv4 and IPv6 addresses, last successful pull, cursor lag and Rebuild history, so that I can see the fleet's health.
37. As a platform engineer, I want the Primary to push new peer lists to every Agent when Probes are added or rebuilt, so that the Mesh stays complete.
38. As a platform engineer, I want the Primary to roll out Agent upgrades over SSH, so that fixing the Agent doesn't mean touching 60 VMs by hand.
39. As a platform engineer, I want the Primary to keep a Vultr Firewall Group current, so that only Probes can reach the Agent's TCP port and only Controllers can reach SSH, with ICMP open.
40. As a platform engineer, I want to move the Primary role between Controllers by editing config, so that I can fail over deliberately and never by accident.
41. As a platform engineer, I want the non-Primary Controller never to call the Vultr API or change Agents, so that two Controllers can't fight over the fleet.

### Agent behaviour and safety

42. As a platform engineer, I want the Agent to keep pinging and buffering for up to 24 h when no Controller pulls, so that a Controller outage doesn't lose data.
43. As a platform engineer, I want the Agent to stop sending Pings, but keep answering them, after 24 h without any pull, so that an unwatched Agent can't flood the network forever.
44. As a platform engineer, I want the Agent to resume pinging on the next pull, so that recovery needs no manual step.
45. As a platform engineer, I want hard limits compiled into the Agent (at least 1 s per Pair per protocol, payload at most 1500 B, at most 1,000 Pings/s in total, a capped number of STAMP sessions), so that a bad config push can't turn the mesh into a flood.
46. As a platform engineer, I want the Agent's CPU and memory capped by the OS, so that a bug can't starve the Probe.
47. As a platform engineer, I want the Agent's local buffer size-capped, dropping the oldest first, so that a long outage can't fill the disk.
48. As a network engineer, I want every TCP Ping to use a new source port, so that Pings spread across ECMP paths and faults that hit only some flows show up.
48a. As a network engineer, I want STAMP Pings to change source port once per Window, so that they too spread across ECMP paths while a Window's Pings stay one session.
49. As a network engineer, I want Windows aligned to wall-clock minutes on every Probe, so that the same Window from different Probes can be compared directly.
50. As a network engineer, I want each Window to carry a mergeable RTT histogram, not just pre-computed percentiles, so that hourly rollups and Baselines are statistically correct.
51. As a platform engineer, I want each Controller to keep its own export cursor for every Agent, so that the two Controllers collect independently and gaps are filled in after an outage.

### Primary Controller records

52. As a network operator, I want the Primary to record every Transition from the first version, so that alert hooks can be added later without changing how data is collected.
53. As a network operator, I want each Controller to compute Pair states independently, so that its Matrix reflects what it can see even when the other Controller is down.

### Later-feature readiness

54. As a future alerting integrator, I want Transitions stored with Pair, Mesh, previous state, new state and Window, so that grouped alerts (one sick Probe = one alert) can be built from them.
55. As a future traceroute integrator, I want the Agent's command interface to have room for an on-demand traceroute command, so that automatic traceroute on Degraded can be added without changing the Agent's design.

## Implementation Decisions

### Modules

- **Agent:** runs on every Probe. Its parts:
  - Ping scheduler: TCP handshake, ICMP echo, Payload Ping and STAMP Ping, for both address families.
  - Responder: a TCP listener that echoes payloads, and a stateful STAMP Session-Reflector on UDP.
  - Window aggregator: builds histograms and counts, and collects lost-Ping records.
  - Probe health sampler: CPU steal, load, clock offset.
  - Local buffer: on disk, size-capped.
  - Fail-closed watchdog.
  - Command-line interface: called by Controllers over SSH.
- **Controller:** runs on two VMs. Its parts:
  - Collector: pulls every Agent with a cursor kept per Agent per Controller.
  - Storage: writes to ClickHouse.
  - State engine: Windows + Baselines → Pair states, Host-suspect flags and Transitions.
  - Web UI: Matrix and drill-down.
  - Primary-only parts: fleet reconciler (Vultr API), firewall reconciler (Vultr Firewall Group), config/upgrade pusher, Transition recorder.
- **Single Rust binary** with `agent` and `controller` subcommands, sharing the type that defines a Window export.
- The Controller reaches the outside world through three narrow interfaces:
  - **Agent transport:** in production, SSH running Agent commands.
  - **Cloud:** in production, the Vultr API: instances, regions, plans, firewall groups.
  - **Clock.**

  Everything else in the Controller depends only on these interfaces.

### Agent ↔ Controller contract (the export format)

- `export --since <cursor>`:
  - Streams all complete Windows after the cursor, followed by the new cursor.
  - Calling it is what counts as "a Controller has pulled" for the fail-closed watchdog.
  - Streaming the same cursor twice returns the same data, so the Controller can safely retry.
- Each exported Window contains:
  - Probe identity (Metro) and Window start time;
  - per Pair × address family × protocol (TCP, ICMP, Payload, STAMP): Pings sent, Pings answered, and an RTT histogram with fixed log-scale bucket edges shared by Agent and Controller;
  - for STAMP only: the count of Pings the far Session-Reflector received, and a Forward and a Reverse one-way delay histogram in the same encoding, so both stay mergeable for rollups and Baselines;
  - lost-Ping records: time, destination, family, protocol, source port, and, for STAMP where it can be told, the direction (Forward or Reverse) the Ping went missing in;
  - Probe health: CPU steal, load, clock offset.
- `apply-config`: replaces the peer list (Metro, IPv4, IPv6 for each peer) and tunable settings, all within the compiled-in caps.
- **The export format is versioned.** A Controller must accept the current version and the one before it, so Agents can be upgraded across the fleet one at a time.
- **Adding STAMP bumps the version** (ADR-0005). A new protocol value is not an additive change: a Controller that does not know it fails to read the Window at all and rejects the whole export, which would leave the Probe Stale behind an error that looks like corruption. The bump turns that into the existing "upgrade the Controllers before the Agents" message, with the cursor kept. The same bump adds tolerance for unknown protocol values, so a fifth protocol never needs another.

### Pinging

- **TCP Ping:** timed from SYN to SYN-ACK against the peer Agent's listener, using a new ephemeral source port every time.
- **ICMP Ping:** echo request/reply, answered by the kernel.
- **Payload Ping:** after a TCP handshake, a ~1400-byte payload whose echo is timed. Runs at a lower rate than the 1/s main Pings.
- **STAMP Ping (ADR-0013):** a STAMP test packet (RFC 8762), unauthenticated and without RFC 8972 TLVs, sent over UDP and reflected by the peer's Agent. Both ends timestamp it, so one Ping yields four times: sent, received by the reflector, sent back by it, and received here.
  - The round-trip time reported is **corrected**: the reflector's own turnaround is subtracted, which no other protocol here can do.
  - The reflector is **stateful**, keeping a sequence counter per session, which is what makes Forward and Reverse loss distinguishable.
  - Session identity is the 5-tuple; without TLVs there is no session id to carry. The source port changes once per Window, so Pings still spread across ECMP paths while a Window's Pings remain one session.
  - A configurable high UDP port, not the standard 862, which is privileged and unnecessary when every peer is our own Probe. Agent config carries it beside the TCP port.
  - One traffic class (default/CS0).
- Rate: 1 Ping/s per Pair per protocol per family.
- **Timeouts:** a Ping not answered within a fixed timeout counts as lost. The timeout is shorter than the TCP SYN retransmit, so it is never confused with a retransmitted handshake.

### Compiled-in safety caps

- At least 1 s between Pings for the same Pair and protocol.
- Payload at most 1500 B.
- At most 1,000 Pings/s in total.
- A capped number of concurrent STAMP sessions the Session-Reflector will hold, as the TCP responder caps concurrent echoes; idle sessions expire.
- Configuration may lower these limits, never raise them.
- The OS-level CPU and memory caps live in the systemd unit, which the Primary installs.

### Fail-closed

- If no export call arrives for 24 h, the Agent stops sending Pings, keeps answering them (the TCP responder and the STAMP Session-Reflector both keep running), and keeps sampling Probe health.
- It resumes on the next export call.

### Storage (ClickHouse, one per Controller)

| Table | Contents | Kept |
|---|---|---|
| `windows` | key: source, destination, family, protocol, Window start; sent and answered counts; histogram; for STAMP also the reflector-received count and the Forward and Reverse one-way delay histograms | 90 days |
| `windows_hourly` | rollups of `windows`, with histograms merged | 2 years |
| `lost_pings` | individual lost Pings, with their direction where it can be told | 90 days |
| `probe_health` | Probe health readings per Window | 90 days |
| `probes` | Metro, instance id, IPv4 and IPv6 addresses, Rebuild history | — |
| `transitions` | Pair, family, previous state, new state, Window | written by the Primary only |

- **Baseline:** the p50 of the Pair's merged histograms over the trailing 7 days, ignoring Windows before the Pair's last Rebuild.

### State engine rules (per Pair, per Mesh, per Window, from TCP by default)

The checks run in this order:

1. **Stale:** this Controller has no Window from the source Probe.
2. **Unreachable:** Pings were sent and none were answered.
3. **Degraded:**
   - yellow if p50 > Baseline + max(10%, 5 ms), or loss > 0.5%;
   - red if p50 > Baseline + max(25%, 15 ms), or loss > 2%.
4. **Healthy:** otherwise.

Further rules:
- **During the 24 h after a Rebuild,** or whenever no Baseline exists yet, only loss can make a Pair Degraded.
- **Host-suspect:** set for a Probe in a Window when its CPU steal is over a configurable threshold (default 10%). It is shown on the Probe's row and column and does not change any Pair's state.
- **Clock-suspect (ADR-0015):** set for a Probe in a Window when its clock offset from its time source is over a configurable threshold. Like Host-suspect it is shown on the Probe's row and column and changes no Pair's state; unlike it, it discredits only one-way delay, leaving round-trip time and loss fully in use.
- **STAMP is judged like the others.** A STAMP cell is coloured by its corrected round-trip time against a STAMP Baseline, with the same limits and the same loss rules as TCP, since it sends at the same rate. One-way delay and loss direction colour nothing: they are evidence on the Pair page.
- **One-way delay is published but gated** (ADR-0015). The Controller corrects a Pair's absolute one-way delay using both Probes' clock offsets for that Window, and withholds the figure when either Probe is Clock-suspect or when the combined clock error is too large a fraction of the delay being measured. Delay *variation* and loss *direction* are never gated: neither has a clock term. A Probe's Reverse measurements never set the reverse Pair's state; they are kept as a consistency check against the far Probe's own Forward measurement.
- **Transitions:** a Transition is a state change between consecutive Windows. It is recorded by the Primary only.
- **Payload loss span:** Payload Pings run about 6 per Window, so their loss is summed over the shown Window and the previous `payload_loss_windows` - 1 (default 10, about 60 Pings) before the loss limits apply. Unreachable and latency stay per Window. One lost Payload Ping in 60 is 1.67%: yellow, as for TCP.
- **The loss rules above are ADR-0004's and were superseded by ADR-0008.** TCP and ICMP loss is now summed over a trailing span too (`loss_windows`, default 15), red is over 1% rather than 2%, no verdict is given until the span holds `loss_min_pings` (default 300), a span over the limit colours a cell only while loss is still happening (`loss_recent_windows`, default 5), and ICMP is judged against the limits times `icmp_loss_factor` (default 3) because routers rate-limit echo replies. Unreachable and latency remain per Window. **STAMP follows the TCP rules exactly**, since it sends at the same rate; it takes no ICMP factor, because its reflector is our own Agent and not a router's slow path.
- All thresholds are configuration; the values above are the defaults.

### Fleet and firewall reconciliation (Primary only)

**Fleet reconciliation (Vultr Inventory only, see "Inventory" below):**
- Wanted state: the Metros listed in config and the OS image.
- **Metro list:** the first deployment covers Vultr's public regions only. A seed command fills the config's Metro list from the API's public region list (id, city, continent). The API has no coordinates, so the Map's latitude and longitude for public regions come from a table that ships with the Controller.
- **Adding sites later:** extra, non-public sites will be added by hand once API access to them is set up. Adding one must take only a config edit and the next reconcile, with no code change:
  - the Metro list accepts ids that aren't in the public region list, each with its own display name, continent and coordinates;
  - the Primary uses the same plan selection and bootstrap for them;
  - a Metro the Cloud interface can't provision yet is reported and skipped, and doesn't block the others;
  - a newly added Metro appears as a new row and column; existing Pairs' history and Baselines are unaffected;
  - every Agent receives the updated peer list.
- **Plan selection:** availability varies by site, so the plan is chosen separately for each Metro, from the plans the Cloud interface reports available in that Metro:
  - only shared-CPU plans that include a public IPv4 address (IPv6-only plans are excluded, because each Probe needs both families);
  - the lowest monthly cost wins; ties go to the smaller memory size;
  - config may pin a plan for a Metro, which overrides the rule;
  - the chosen plan is recorded on the Probe;
  - a Metro with no qualifying plan is reported and skipped, never failed silently.
- Actual state: from the Cloud interface.
- The Primary creates missing Probes with cloud-init that installs the Controllers' SSH public keys, then installs the Agent and systemd unit over SSH, then pushes peer lists to every Agent.
- It reports extra Probes but deletes them only through an explicit command.
- **Rebuild** is an explicit command. It replaces the Probe's VM, keeps the Probe's Metro identity, records the Rebuild and resets that Probe's Baselines.

**Inventory (ADR-0007):**
- `fleet.inventory` selects where the Probe list comes from: `"csv"` (default) or `"vultr"` (opt-in, needs an API key; everything under "Fleet reconciliation" above applies only to this mode).
- **CSV Inventory:**
  - One row per Metro, with a header row.
  - Required columns: `metro` and `ipv4`. Optional columns: `ipv6` (blank means IPv4 Mesh only) and `name`, `continent`, `latitude`, `longitude`.
  - Public region ids take name, continent and coordinates from the built-in table unless the row gives them. Non-public ids must give them.
  - VMs are provisioned by hand in bulk with the Controllers' shared SSH public keys installed.
  - Both Controllers read their own copy of the file and re-read it every reconcile round.
  - The Primary installs the Agent over SSH on every Probe in the CSV, then pushes peer lists. It reports rows it can't reach and retries them next round, and they never block the others.
  - Nothing creates or deletes VMs.
  - **Rebuild:** a Metro whose `ipv4` or `ipv6` changes between reads counts as a Rebuild. `rebuild-probe --record-only --metro M` records a Rebuild for a VM rebuilt behind the same address.
  - A malformed CSV is reported, and the last good Inventory is kept.

**Firewall (ADR-0006):**
- `fleet.firewall` selects the mechanism: `"host"` (default), `"vultr"` (the Vultr Firewall Group, ticket 13; needs the Vultr Inventory) or `"none"`.
- Wanted rules, for both IPv4 and IPv6: the Agent's TCP port and its STAMP UDP port from Probe IPs only; SSH from Controller IPs and the configured admin ranges only; ICMP from anywhere.
- **Host firewall:**
  - The pushed Agent config carries the firewall: Controller IPs, admin ranges and on/off. The Agent applies it to its host as one nftables table it owns, replacing the table atomically on every config.
  - The input chain drops by default. It always allows established and related traffic, loopback, and ICMPv6 neighbour discovery.
  - The Agent refuses (keeps the previous rules and reports it) any rule set that wouldn't allow SSH from the address of the session that pushed it.
  - With the firewall off or absent from config, the Agent removes its table.
- **Vultr Firewall Group:** as built in ticket 13, kept as the optional alternative.

### Two Controllers

- **Placement:** Controllers run in New Jersey (`ewr`) and Frankfurt (`fra`). `ewr` is the Primary at first.
- Each Controller collects every Agent with its own cursor into its own ClickHouse and computes states independently. They never coordinate.
- The `primary` flag lives in each Controller's config. A Controller without it never calls the Cloud interface's mutating operations, never runs `apply-config` or upgrades, and never writes Transitions.

### Alerts (Primary only, ticket 20)

- **Unit:** one Alert per Problem as the Triage view groups them. When a Problem changes shape (a Pair grows into a sick Probe, or shrinks back), the old Alert resolves as "superseded" and the new one fires at once. Alert ids are deterministic: the Problem's subject plus the Window it started in.
- **Kinds and timing:** network Alerts for Unreachable and red Degraded (yellow never alerts), firing after 3 bad Windows in a row and resolving after 5 good ones. "Probe lost" Alerts for a Stale Probe, firing after 3 Windows and resolving on its first fresh export. All three numbers are configurable. When more than half the Probes are lost, or a network outage is widespread, one Alert replaces the individual ones.
- **Webhooks:** `[[alerts.webhooks]]` in the Controller's TOML, each with a name, `url`, `format` (`slack` for Slack and Mattermost, `json` for Grafana and anything else), a minimum severity, the kinds it receives, an optional `repeat_every` (off by default) and an optional auth header. The URL lives in the file and must never appear in the UI, the API or logs.
- **Delivery:** messages are queued in ClickHouse and retried with backoff for up to 24 hours, in order per Alert, across restarts. A failing webhook is shown on every page and on the Probe list.
- **Links:** optional `alerts.base_url`; when set, Alerts link to the Problem in Triage and to the Pair or Probe.
- **Silences:** automatic while the Primary rebuilds or upgrades a Probe (until healthy, with a renewed operation lease in `silence_leases` so an interrupted operation's Silence ends after 5 minutes without a heartbeat instead of the hour cap), and for a noticed or recorded Rebuild (until healthy, at most 1 hour); manual with `silence --metro X --for 2h --reason ...` or the Primary's Probes page control (fixed 24 hours, required reason, liftable early while preserving the planned span), shown in the UI. Terminal outcomes are append-only `silence_events` (`finished`, `released`, `expired`) consulted with the row and latest lease, so terminal state wins over heartbeats and releases are persisted for every read path on that database; a separate Secondary host has its own ClickHouse (ADR-0003). The Primary can clear one exact stored automatic operation Silence from the Probes page (only when it is finished or its lease is stale; the page shows operation state and lease age) or via `clear-automatic-silence`, never a manual one or a derived Rebuild Silence. Automatic Silences are never cancelled by lifting a manual one.
- **Primary handover:** the new Primary re-derives open Problems from its own data and sends them under the same ids.
- **Heartbeat:** optional `alerts.heartbeat_url`, pinged every Window, so an outside service can alert when the Primary stops.
- **Test:** `pingmesh controller test-alert --webhook NAME` sends a marked test firing and resolved message and reports the HTTP result.

### Web UI

- Served by each Controller over HTTP, bound to a configured internal address. The app has no authentication of its own.
- **Three views**, all kept (chosen from the UI prototype, see below). They share the Mesh (IPv4/IPv6) and protocol (TCP/ICMP/Payload/STAMP) controls and the current Window:
  - **Matrix:** the full source-by-destination grid, grouped by continent, with p50 in each cell. Clicking a cell opens a side panel with the Pair's p50 history against its Baseline, the reverse Pair, and a link to the same Pair in the other Mesh.
  - **Triage:** exceptions first. A large Problem count, a thumbnail of the whole Matrix, and the list of Problems, worst first. Each Problem has a 60-Window timeline and expands to its Pairs.
  - **Map:** Metros on a world grid. Arcs from the selected Metro are coloured by Pair state, with a From/To switch for direction. Dot fill shows the Metro's own health; a ring means it has a few bad Pairs. A side list shows every peer's p50 as a bar with a Baseline tick.
- **Vultr theme** in every view: white text on dark blue, Vultr-blue selected controls, and the VULTR wordmark (all caps) or the official logo in the header next to "Pingmesh". Brand colours live in one set of style variables, to be confirmed against the brand guide.
- Server-rendered HTML for the views, the Pair side panel and the Probe list.
- JSON endpoints return the same models the views render (Matrix cells, Problems, Map). The UI and tests both use them.
- **Prototype:** all three views exist as a throwaway prototype on branch `prototype/pingmesh-ui-concepts` (`prototype/pingmesh-ui/`). Use it as the visual reference; rewrite properly, don't promote it.

## Testing Decisions

### What a good test is

- It checks external behaviour at a seam: what goes in through the seam's inputs and what comes out of its outputs.
- It never checks internal structure (module layout, private types, how the scheduler works inside).
- A test should keep passing through any refactor that doesn't change behaviour.

### Seam 1: the Agent as a black box

- Run the real Agent binary, two or more at once, on loopback addresses or in Linux network namespaces, impairing the path to inject loss, one-way impairment and size-dependent drops.
- **Impairment is done with nftables, not `tc netem`.** The sandbox these tests run in has no netem (found in tickets 04 and 07), so every impairment is expressed as nftables rules in the sending node's output chain, which is directional by construction. Adding STAMP needs three siblings of what exists: block UDP alone, extend the existing random Ping loss to cover STAMP requests, and drop STAMP *replies* at the far node, which gives Reverse loss while Forward stays clean. Reply-dropping cannot use connection tracking, so it matches packet by packet as the existing partial-drop impairments do.
- **A stand-in Session-Reflector** in a node, answering with timestamps the test chooses, is the seam for one-way delay. Without netem there is no network-level way to make one direction slower than the other, and this drives a real socket end to end while fixing all four timestamps. It mirrors the stand-in TCP listener these tests already use. A netem-based delay impairment can be added later and skipped where netem is missing.
- Drive the Agents only through their command line (`apply-config`, `export`) and the network.
- Behaviours to cover:
  - Windows line up with minutes and contain the expected counts and histograms.
  - Injected loss shows up as lost-Ping records, and TCP source ports vary from Ping to Ping.
  - Payload Pings catch a large-packet drop that small Pings miss.
  - Blocking UDP alone makes the STAMP view fail while TCP, ICMP and Payload stay Healthy, and the reverse.
  - A STAMP Ping's round-trip time excludes the reflector's turnaround: a deliberately slow reflector leaves it unchanged while the TCP round trip to the same peer rises.
  - Against a stand-in reflector with chosen timestamps, the Forward and Reverse delays come out as set, and the two sum to the corrected round-trip time.
  - Dropping STAMP requests gives Forward loss and dropping STAMP replies gives Reverse loss, in both the per-Ping records and the reflector-received count; a Ping whose direction cannot be told is recorded as unknown rather than guessed.
  - A STAMP source port is constant within a Window and differs between consecutive Windows.
  - An impairment in one direction affects only that Pair.
  - Exporting with the same cursor twice gives the same data.
  - Compiled-in caps hold even when config asks for more.
  - Fail-closed: pinging stops after the configured period with no export (test builds may shorten the timeout; the production 24 h stays fixed), answering continues, and pinging resumes on the next export.
  - The local buffer stays within its cap.
- IPv6 is covered using namespace-local addresses.

### Seam 2: the Controller with fakes at its edges

- The real Controller runs with:
  - a fake Agent transport that serves scripted export streams;
  - a stub Cloud that records calls and holds an in-memory fleet and firewall group;
  - a controllable Clock;
  - a real ClickHouse in a container.
- Results are observed only through the Matrix JSON endpoint, the HTML pages, the `transitions` table and the calls recorded by the Cloud stub.
- Behaviours to cover:
  - Each state is reached (Healthy, yellow and red Degraded, Unreachable, Stale), including the threshold floors for short Pairs.
  - Baseline is calculated from 7 days of merged histograms.
  - After a Rebuild, only loss counts for 24 h.
  - Host-suspect sets the flag but leaves states alone.
  - Stale greys the row and leaves the column.
  - Transitions are recorded once per change, and only by the Primary.
  - A non-Primary Controller makes no mutating Cloud calls.
  - Fleet reconciliation creates missing Probes and never deletes extras without the command.
  - Firewall reconciliation converges to the wanted rules.
  - Gaps are filled in when a scripted transport fails and recovers.
  - The previous export format version is accepted, and a version from the future is refused with the "upgrade the Controllers" message and the cursor kept.
  - An unknown protocol value in an otherwise readable Window is ignored rather than rejecting the export.
  - A Probe over the clock threshold is Clock-suspect, every Pair touching it withholds its absolute one-way delay, and its round-trip and loss readings are still used.
  - A Pair whose Probes are both inside the threshold still withholds the absolute figure on a path short enough for the clock error to swamp it, while its delay variation stays visible.
  - Clock-suspect changes no Pair's state and records no Transition.
  - Hourly rollups match a recomputation from one-minute Windows, for the one-way delay histograms as well as the round-trip one.

### End-to-end smoke tests (few, slow)

- Three Agents in network namespaces and one Controller reaching them over real SSH to localhost, with a stubbed Cloud.
- Purpose: check the wiring between SSH, the export format and ClickHouse, not the logic.
- Checks: a Matrix appears with the expected states for one injected impairment; one Agent upgrade and one config push succeed.

### Prior art

- None in this repository (greenfield). These tests become the pattern for future work.

## Out of Scope

- **Traceroute**, automatic or on demand: moved into scope, planned as ticket 22 (not built yet). The Agent's command interface only reserves room for it today.
- **Alert message templates**, and the non-Primary Controller watching the Primary. Alert delivery itself is now in scope (see "Alerts", ticket 20).
- **More than one Probe per Metro**, and anything else for telling a sick Probe VM from a sick Metro network beyond Host-suspect (ADR-0001).
- **Automatic failover** of the Primary role, or any coordination between Controllers (ADR-0003).
- **Customer-facing latency maps,** SLA reports and public access to the UI.
- **Authentication in the app.** Access is restricted by network placement or an external SSO proxy.
- **Measuring Vultr private/VPC networking.** Only public IPv4 and IPv6 paths are measured.
- **Multi-round-trip measurements** such as throughput or TCP slow-start effects. Pingmesh §6.4 notes single-packet RTT misses these.
- **Per-DSCP measurement.** STAMP can mark test packets by traffic class, and seeing CS0 and EF diverge is the usual reason operators want it. It is deliberately left out: it turns the storage key from (Pair, family, protocol) into (Pair, family, protocol, DSCP) and multiplies the Matrix. In STAMP it also rides in an RFC 8972 TLV, so taking it means taking the TLVs (ADR-0013, ADR-0014).
- **RFC 8972 TLVs** of any kind, and authenticated or encrypted STAMP. Both ends are our own Agents on a firewalled port.
- **Probing reflectors that are not Probes** — customer equipment, peer and transit routers, vendor gear. An unauthenticated STAMP sender reaches the TWAMP-Light installed base on the wire, so this stays possible, but the destination would not be a row or column of the Matrix and so needs its own design (ADR-0013).
- **Full TWAMP** with its TCP control channel, and TWAMP-Light (ADR-0013).
- **PTP or NIC hardware timestamping.** It would make absolute one-way delay sound on short paths, but needs hardware the Probes' virtualised NICs do not expose (ADR-0015).
- **Fleet-wide infrastructure-as-code** (Terraform and the like) for the Controllers and Probes. The `deploy/` scripts (ticket 21) create the VMs and install a Controller with ClickHouse, but keep no desired state beyond Vultr's tags and `inventory.csv`.

## Further Notes

- Scale:
  - about 60 Probes; about 3,540 Pairs per Mesh and about 7,080 in total;
  - about 354 main Pings/s per Probe across TCP, ICMP and STAMP, plus Payload Pings, against a compiled-in cap of 1,000/s;
  - about 40.8M rows of one-minute Windows per day per Controller at 60 Probes over both Meshes and four protocols (~7,080 ordered Pairs × 4 protocols × 1,440 minutes), about 30.6M before STAMP; size ClickHouse with `system.parts`/`system.parts_columns` before a fleet-wide rollout (ADR-0015).
- Settled:
  - **Metro list:** public regions for the first deployment; extra sites added by hand later.
  - **Plan:** the smallest available plan in each Metro.
  - **Host-suspect threshold:** 10% steal.
  - **Controllers:** `ewr` (Primary) and `fra`.
- Later, not blocking: the extra non-public sites, added by config edit once API access to them is set up.
- Probes need time sync (chrony) for wall-clock Windows. Round-trip measurement does not depend on synced clocks, and neither does loss direction. **Absolute one-way delay does**, and no single STAMP exchange can separate path asymmetry from clock offset: the two directions' estimates are biased in opposite ways and only their sum is clean. The Controller corrects from both Probes' reported clock offsets, which leaves about ±1–2 ms — negligible on a long inter-continental Pair, decisive on a short one. Hence the gating in ADR-0015.
- Supersedes the earlier free-form design notes that were in this file. Decision rationale lives in `docs/adr/`; for the fourth protocol see ADR-0013 (STAMP rather than TWAMP or TWAMP-Light), ADR-0014 (the wire code is vendored, not depended on) and ADR-0015 (one-way delay is published but clock-limited).
