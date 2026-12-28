# Judge TCP and ICMP loss over 15 Windows, and call red at 1%

Amends [ADR-0004](0004-baseline-relative-colouring.md) (its loss limits and the "per Window" loss check).

## Context

ADR-0004 coloured a Pair red when more than 2% of **one Window's** Pings were lost. A Window holds 60 TCP Pings, so that rule really says: red if **2 or more of 60** were lost in a minute (3.3%), and yellow if 1 was (1.7%). Alerts fire after 3 red Windows in a row (ticket 20).

When the Mesh grew to 32 Probes, long-haul Pairs (Europe, Asia, Africa, Hawaii to North America) began to flap: red, resolved, red again over 30 minutes, with Pairs of new Probes (no Baseline yet, so coloured by loss alone) the worst. The cause was not the Agent. An independent review of the Agent, the nftables rules, the Window accounting and the classifier found no mechanism that invents loss; a Ping counts as lost only if its SYN or SYN-ACK did not make the round trip within 900 ms, and no path answers later than that without queuing that is itself a fault. The cause was statistical: a single minute is too few samples to tell 1% loss from chance, in either direction.

With independent Pings and a true round-trip loss rate p (both directions of a Pair are judged, so either can turn it red), simulated for 25 days of minutes:

| True loss | Old rule (1 min, red over 2%): episodes a day, share of time alerting |
|---|---|
| 0.5% | 0.7 a day, 0% |
| 1% | 12 a day, 9% (and a 1% fault is caught within an hour only about half the time) |
| 1.5% | 27 a day, 54% |
| 2% | 11 a day, 91% |

So the old rule flapped on real 1 to 2% loss and rarely held an Alert open, while it had the two failure modes at once: it missed a steady 1% and woke someone for chance.

The owner's position is that 1% packet loss is already bad, and 2% is an outage, so the answer cannot be to raise the limit. More samples are needed per decision.

## Decision

- **Loss is judged over the trailing `loss_windows` Windows (default 15, about 900 TCP Pings)** for TCP and ICMP, summed the same way Payload loss already is (`payload_loss_windows`). Windows without Pings for the Pair are skipped, not counted as clean.
- **Red when loss over that span is more than 1%** (`red_loss_pct`, was 2.0 over one Window). Yellow stays at more than 0.5% (`yellow_loss_pct`). Both are strict: 9 lost of 900 (exactly 1.00%) is yellow, 10 is red.
- **Unreachable and latency stay per Window.** Nothing answered in the shown Window is Unreachable at once, with no waiting for a span. The latency check against the Baseline is unchanged.
- Alert timing is unchanged (fire after 3 red Windows, resolve after 5 good ones); `alerts.fire_after_windows` and `resolve_after_windows` still tune it.
- All four numbers are settable under `[thresholds]` (`loss_windows = 1` with `red_loss_pct = 2.0` restores ADR-0004's rule).

Simulated the same way, the new rule (15 Windows, red over 1%):

| True loss | Episodes a day, share of time alerting |
|---|---|
| 0.1% | 0, 0% |
| 0.3% | 0.1 a day, 0% |
| 0.5% | 6.4 a day, 4% |
| 1% | 28 a day, 74% |
| 1.5% | 1.4 a day, 99% |
| 2% and up | 0, steady |

and a 1% fault is Alerted in under half an hour (median 16 minutes, within 90 minutes in every simulated onset); 2% in 9 minutes; 5% in 5 minutes.

## Considered Options

- **Only raise `red_loss_pct`** (for example to 5%). Silences the noise but also a real 1 to 4% fault, which is what the owner wants caught.
- **Require 3 lost Pings in the Window.** Cuts the chance flapping but still judges 1% on 60 samples, so a steady 1% shows only in a minority of Windows.
- **A span of 5 or 10 Windows.** 10 Windows with red over 1% flapped on 0.5% loss 13 times a day (15 Windows: 6), and 5 was worse. 30 Windows are quieter still but take about 29 minutes to Alert on 1% loss and keep a Pair red for half an hour after a blip.
- **Hysteresis (fire at over 1%, resolve under 0.5%), or `resolve_after_windows = 10`.** Would calm the band around 1% (10 good Windows to resolve cut the 1% row from 28 to 16 episodes a day in the simulation), but changes every Alert kind, or adds a mechanism to the Alert state machine. Left for later; set `[alerts] resolve_after_windows = 10` if the band bothers you.
- **Keep Matrix colours per Window and give only Alerts a span.** Two meanings of "red" in one UI; rejected.

## Loss is not judged until the span holds 300 Pings

The real-SSH smoke test showed a brand-new Pair red on 1 lost Ping of 82 (a partial first Window plus a full one): 1.2%. A first fix required 2 lost Pings over a span; an independent review (an Opus advisor, at the owner's request, after the owner objected that "loss is loss") found it wrong. It did not cover a first Window alone, it only moved the problem by one Ping (2 of 120 is 1.7%, still red), and at a true 0.3% loss about 10% of new Pairs would still go red in their first 3 minutes.

The distinction is between **reporting** and the **verdict**. Every lost Ping is always reported: the counts are in every cell (`loss_sent`, `loss_answered`), in the tooltip, and in the lost-Ping table. Colour and Alerts are a statistical verdict, and 1 lost of 82 is not evidence of loss above 1%: a path with a true 0.3% loss gives it about one time in five. So:

- TCP and ICMP loss is **judged only once the span holds at least `loss_min_pings` Pings (default 300, five Windows)**. At 300, red needs 4 lost (1.33%): a real 2% fault is red about 85% of the time at the 5th minute, and a 0.3% background about 1.3% of the time.
- Below that the cell says so (`loss_judged: false`, and the tooltip "loss is not judged yet") and loss colours nothing and starts no Alert.
- **Unreachable and latency are not held back**: nothing answered in the shown Window is Unreachable at once.
- The gate applies after a restart or a gap too, where the span is thin again. It does not apply with `loss_windows = 1` (the old rule) or to Payload, whose single drop is its signal (ADR-0004).
- `loss_min_pings = 0` turns it off.

## A burst stops colouring after five quiet Windows, and ICMP has looser limits

Two flaws were found in review of the 15-Window rule (ADR-0009):

- **A short blackhole stayed red for 15 minutes.** 10 seconds of total loss is 10 of 900 Pings (1.1%), and it stays in the span until the span has moved past it. Now a span over the limit colours the cell only while loss is still happening: at least one Ping lost in the last `thresholds.loss_recent_windows` Windows (default 5; 0 turns it off). The same burst is red for about 5 minutes. The counts stay visible, and the tooltip says "the burst is over". A sustained 1% loss still colours the cell, because it loses Pings in nearly every 5-Window stretch (at 2% the chance of a quiet stretch is 0.2%).
- **ICMP was weighed like TCP.** Routers answer ICMP echo from a slow path and rate-limit it, so ICMP loss on a healthy path is common and says little about the traffic that matters. ICMP loss is judged against the limits times `thresholds.icmp_loss_factor` (default 3: red over 3%, yellow over 1.5%). TCP and Payload keep 1% and 0.5%. Set it to 1 to weigh them equally.

The simulation in this ADR assumed lost Pings are independent. Real loss comes in bursts, which makes the 15-Window sum noisier than the simulation said and is why the burst rule matters. With about 4,000 monitored series the 0.5% to 1% band will always have a few flapping Pairs; that is a yellow cell, not an Alert (Alerts need red for 3 Windows in a row), so it is left alone.

## Alerts that flap

The burst rule makes cells clear sooner, so a Pair with repeated short bursts goes red and clear many times, and with a 5-Window resolve each cycle sent a FIRING and a RESOLVED. Two changes: `alerts.resolve_after_windows` is now 15 (it was 5), the length of the loss span, so a Pair needs 15 clean minutes to resolve; and an Alert that fires `flap_after_fires` (3) times for one subject within 6 hours is marked flapping, says so in its title, and resolves only after 60 good Windows. A relapse while an Alert is still open sends nothing. The cost is slower RESOLVED messages (15 minutes after recovery, 60 for a flapper); firing is unchanged. `flap_after_fires = 0` turns the damping off.

## Consequences

- **A band around 1% is inherently undecided.** Loss near the limit flaps (the 1% row above): no finite sample can do better. Loss under about 0.3% stays quiet and 1.5% and up is solid. Keep the limit where the operator's definition of "bad" is, and read the Pair page when it flaps.
- **Colours lag.** A Pair stays yellow or red for up to 15 minutes after loss stops, because the span still holds the lossy Windows, and a one-minute total outage (60 lost of 900 is 6.7%) stays red for 15 minutes. Unreachable still shows at once, and the Matrix cell tooltip gives the shown Window's own loss and then what the span saw ("the colour is judged over the last 15 Windows: 6 of 900 Pings lost, 0.67%"); the JSON carries both (`sent`, `answered` and `loss_sent`, `loss_answered`).
- **A new Pair has fewer than 15 Windows of Pings** and is judged over the ones it has, so its first minutes are as noisy as the old rule. Pairs of a Probe just added are quiet only after a few minutes.
- **The Matrix and Triage queries read 15 Windows of counts** for TCP and ICMP, not one: one extra aggregate query per rendered Matrix, the same as Payload already did.
- **An Alert's start time is the first red Window of the span-based run**, a little after the loss began.
- The Agent is unchanged by this decision. (A separate fix in the same change stops a Ping result that arrives after its Window was written from reopening that Window; see `Aggregator::record`.)
- Operators who want the old behaviour set `loss_windows = 1` and `red_loss_pct = 2.0`. The tests' fixtures do (`support::fixture_thresholds`), so they can build a Pair's story one Window at a time; `tests/loss_span.rs` tests the defaults.
