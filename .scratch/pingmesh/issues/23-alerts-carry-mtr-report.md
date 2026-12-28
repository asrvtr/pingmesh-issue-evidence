# 23: Alert webhooks carry the `mtr --report`

**Status:** resolved.

**Why:** an Alert says a Pair is losing packets; the next question is where. The owner asked for the
`mtr --report` showing where the loss is detected to be attached to the Alert itself.

**What was built:** a *firing* message (and each repeat) of a Pair Alert carries the newest trace of each
direction of the Pair in the Alert's Mesh, if it is at most 30 minutes old:
- `json` webhooks: `traces: [ { source, destination, mesh, protocol, traced_at, path_changed,
  loss_starts_at_hop, report } ]`, where `report` is mtr's own text. Absent when there is none.
- `slack` webhooks: one code block per direction, `*mtr --report* ams -> fra (ipv4 tcp, ...)`, each cut
  to 2000 characters on a line boundary.
- The traces are the ones taken when the Pair went red (ticket 22, Transition traces), which is about
  three minutes before the Alert fires. **The message never waits for a trace and never runs one.** If
  there is none (traces off, Probe busy, host-suspect, mass event, mtr missing), the Alert goes out as
  before and a trace is queued, so the next repeat has one.
- Resolved messages, Probe Alerts and network-wide Alerts carry none. A Pair Alert has a `Traces` link
  to the Pair page's Traces section.

**Not verified:** the Slack rendering of long reports in a real workspace.
