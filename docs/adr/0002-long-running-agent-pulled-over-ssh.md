# Long-running Agent, results pulled over SSH

"Controlled over SSH" does not mean running `ping` over SSH. Each Probe runs an Agent all the time that pings on its own clock and keeps 24 h of Windows on local disk. Controllers collect with `agent export --since <cursor>` over SSH. Running ping over SSH each cycle was rejected because measurement would stop whenever a Controller did, and 60 SSH sessions per cycle add timing jitter. Having Agents push over HTTPS was rejected so SSH stays the only channel and Controllers need no open inbound port.

## Consequences

- The Agent fails closed: if no Controller has pulled for 24 h, it stops sending Pings but keeps answering them.
- Each Controller has its own cursor per Agent, so two Controllers can collect independently (ADR-0003).
- Later features (traceroute) need a command channel from Controller to Agent; it also runs over SSH.
