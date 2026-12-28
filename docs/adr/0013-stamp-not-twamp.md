# The fourth protocol is STAMP, not TWAMP or TWAMP-Light

Relates to [ADR-0004](0004-baseline-relative-colouring.md) (per-protocol Baselines) and [ADR-0005](0005-export-format-versioning.md) (the format bump this needs).

## Context

The owner asked for TWAMP as a fourth polling protocol next to TCP, ICMP and Payload Pings. "TWAMP" names three different things, and the choice between them decides the wire format, the code we can borrow and what the Agent has to run.

- **TWAMP (RFC 5357, Standards Track)** is two protocols: TWAMP-Control over TCP port 862, which negotiates sessions, and TWAMP-Test over UDP. Per RFC 8545 an implementation must have both to be standards-track TWAMP.
- **TWAMP-Light** is Appendix I of RFC 5357, nine paragraphs, and its table of contents marks it *(Informative)*. It defines no packet format of its own, reuses TWAMP-Test's, and leaves session setup and DSCP to "non-standard means". Errata 3511 was filed because readers were treating the appendix as a specification; it was **Rejected**, so the ambiguity stands.
- **STAMP (RFC 8762, Standards Track)** exists because of that ambiguity. Its introduction says so: interoperability among TWAMP-Light implementations "is difficult because the composition and operation of TWAMP Light were not sufficiently specified in [RFC5357]". RFC 8972 adds optional TLVs on top.

All three carry the same four timestamps — T1 sent, T2 received by the reflector, T3 sent back by it, T4 received here — so all three can report a round-trip time with the peer's handling time taken out, and a one-way delay in each direction.

The Pings run between Probes only. Both ends are our own Agents, so no vendor's reflector has to be matched.

## Decision

**STAMP (RFC 8762), unauthenticated, with no RFC 8972 TLVs.** The export calls it `Protocol::Stamp` and the Matrix toggle says STAMP; the GLOSSARY entry is *STAMP Ping*, with TWAMP listed as a term to avoid.

- **A stateful Session-Reflector.** RFC 8762 allows the reflector to be stateless (it copies the sender's sequence number back) or stateful (it keeps its own per-session counter). Only the stateful form tells Forward loss from Reverse loss, which is the thing this protocol is being added for and which ICMP cannot give us. The provisioning it needs is already paid for: every Agent is pushed its peer list by `apply-config`.
- **Session identity is the 5-tuple** (RFC 9503), since without TLVs there is no Session ID to carry. The source port rotates once per Window, so Pings still spread across ECMP paths while the 5-tuple holds still for the length of one Window.
- **A configurable high UDP port, not 862.** RFC 8762 makes 862 the default, but it is privileged, and nothing outside the Mesh has to find us. `AgentConfig` gains `udp_port` beside `tcp_port`, and the Agent's nftables table gains a UDP-from-peers rule. Unlike ICMP, STAMP then needs no capability at all.
- **One traffic class (CS0).** Per-DSCP measurement is the usual reason to buy TWAMP, and it is deliberately out of scope: it would turn the storage key from (Pair, family, protocol) into (Pair, family, protocol, DSCP) and multiply the Matrix. In STAMP, DSCP rides in RFC 8972's Class of Service TLV, so taking it later means taking the TLVs too.
- **1 Ping/s per Pair per family**, the same rate as TCP and ICMP.

## Considered options

- **Full TWAMP (RFC 5357).** A TCP control channel and a session-negotiation state machine, for in-band DSCP negotiation we have deferred and authenticated modes that mean nothing inside our own mesh. The only credible Rust implementation is `twamp-rs` at v0.2.0, one maintainer, no DSCP.
- **TWAMP-Light.** What the installed base of routers actually speaks, which would matter if we probed other people's gear. We do not, and an informative appendix the IETF itself documented as non-interoperable is a poor thing to build a wire format on.
- **A stateless reflector.** No provisioning at all, but round-trip loss only, which is what ICMP already measures.
- **Port 862.** Standard, and needed to reach a vendor reflector that cannot be reconfigured. It costs `CAP_NET_BIND_SERVICE` on every Probe for no gain inside the Mesh.

## Consequences

- **Probing external reflectors stays possible.** Per RFC 8762 §4.6 an unauthenticated STAMP Session-Sender interoperates on the wire with TWAMP-Light reflectors, which is most of the router installed base. Reaching them needs a target that is not a Probe — a concept the Matrix does not have — so it is a separate feature, not a protocol change.
- **Operators will say "TWAMP".** The glossary names STAMP and lists TWAMP as a term to avoid, for the same reason the rest of it does: the next engineer reading the packets in Wireshark sees RFC 8762.
- **A format bump.** `Protocol` is a plain serde enum, so an older Controller meeting `"protocol":"stamp"` fails to deserialise and `parse_export` rejects the whole export, leaving the Probe Stale and the error looking like corruption. Adding a protocol is therefore not an additive change under ADR-0005: `FORMAT_VERSION` goes to 2, and `#[serde(other)]` tolerance goes in with it so a fifth protocol never needs another bump.
- **The Matrix is unchanged in shape.** A STAMP cell is coloured by its corrected round-trip time against a STAMP Baseline, exactly as the other three protocols are. Forward and Reverse one-way delay and loss direction are evidence on the Pair page, not new Pair states; TCP stays the default view.
- **The reflector keeps answering while the Agent is failed closed**, like the TCP responder. STAMP replies are the same size as the packets that provoke them (RFC 8762 makes packets symmetrical by default), so the reflector is not an amplifier; it is still open to peers only, and `MAX_STAMP_SESSIONS` caps its state the way `MAX_ECHOING` caps the TCP responder's.
