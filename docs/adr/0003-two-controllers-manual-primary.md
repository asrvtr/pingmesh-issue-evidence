# Two independent Controllers, Primary chosen by hand

We run two Controllers in different Metros. Each pulls every Agent and writes to its own ClickHouse, so there are two full copies with no coordination, and a partition that hides a Probe from one Controller usually doesn't hide it from the other. Only the Primary, chosen in configuration, may change things: create Probes through the Vultr API, push config, upgrade Agents, maintain the firewall group, and record Transitions and alerts. Automatic leader election was rejected because the time it is most likely to split-brain is during exactly the network partitions this system exists to watch.

## Consequences

- Failover of the Primary role is a manual config change; the read-only side (collection, Matrix) is unaffected.
- The two Controllers' Matrices can legitimately differ (e.g. one sees a Probe as Stale).
