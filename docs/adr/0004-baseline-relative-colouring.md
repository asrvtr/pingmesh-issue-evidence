# Colour cells by drift from Baseline, not fixed latency thresholds

> **Amended by [ADR-0008](0008-loss-is-judged-over-fifteen-minutes.md):** loss is now judged over 15 Windows and red is over 1% (yellow stays over 0.5%). The latency rules below are unchanged.

Pingmesh coloured cells with fixed limits (<4 ms green, >5 ms red), which works inside one data centre. Between metros, normal latency ranges from about 1 ms to about 300 ms, so we colour by how far a Pair has drifted from its own Baseline (7-day median p50) and by loss. The raw RTT is printed in the cell. Defaults:
- **Yellow:** p50 > Baseline + max(10%, 5 ms), or loss > 0.5%.
- **Red:** p50 > Baseline + max(25%, 15 ms), or loss > 2%.

The fixed floors stop short Pairs flapping on sub-millisecond noise.

## Considered Options

- Hand-set thresholds per Pair: about 3,500 numbers to maintain.
- Statistical (± k·σ): adapts to each Pair, but noisy Pairs rarely flag.

## Consequences

- A Pair with no Baseline (first 24 h after a Rebuild) is coloured by loss only.
- A slow, steady drift gets absorbed into the Baseline. Long-term trend reporting needs the hourly rollups, not the Matrix.
