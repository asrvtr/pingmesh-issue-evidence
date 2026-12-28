# Host firewall on each Probe instead of the Vultr Firewall Group

A Vultr Firewall Group holds at most 50 rules. Our wanted rules need one or two per Probe for the Agent port, so a single group fills up at about 23 Probes, below the public-region fleet. Instead, each Agent applies the same rules to its own host with nftables, from the peer list and Controller addresses the Primary already pushes. There is no rule limit, and the rules travel with the config push we already have.

The Agent owns one nftables table with a default-drop input chain. That makes it the authority for inbound traffic on the Probe. It always allows established traffic, loopback and IPv6 neighbour discovery. It refuses any rule set that wouldn't allow SSH from the address the push came from, so a mistyped Controller address can't lock the Controllers out.

The Vultr Firewall Group code is kept as an optional alternative (`fleet.firewall = "vultr"`), off by default.

## Consequences

- Probes must run the Agent as root, or with CAP_NET_ADMIN, to manage nftables.
- An operator's own nftables rules for inbound traffic no longer take effect on a Probe: our drop policy wins. Admin access goes through the configured admin ranges.
- A Probe whose Agent is not running keeps its last rules.
