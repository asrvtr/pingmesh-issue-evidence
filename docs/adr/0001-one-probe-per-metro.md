# One Probe per Metro; the Matrix is Probe-by-Probe

Each Metro has exactly one Probe, and Matrix rows and columns are Probes. That means a sick Probe VM looks the same as a sick Metro network: its whole row and column go Degraded or Unreachable together. We accept that in exchange for half the fleet and a simpler model. Pingmesh solved the same problem by having many servers under each switch. Our mitigation is the Host-suspect flag (e.g. high CPU steal), which marks a Probe whose readings may come from its own VM rather than the network.

## Consequences

- Adding a second Probe in a Metro would change the Matrix's unit from Probe to Metro: a model change, not a config change.
- A Probe is identified by its Metro, so a Rebuild keeps its row's history (see GLOSSARY: Rebuild).
