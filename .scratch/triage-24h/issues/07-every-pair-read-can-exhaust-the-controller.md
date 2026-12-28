# 07: The oracle read can exhaust the Controller, and anyone can ask for it

**What to build:** `?read=every-pair` stops being a way for an unauthenticated request to kill the
Controller.

`?read=every-pair` is the slow-path oracle from ticket 02: it skips the narrowing and judges every Pair
in the mesh, so a test can prove the narrowed answer is the same one. It is also a query string on an
ordinary `GET`, so anything that can reach the Controller can ask for it.

The whole day's histograms for every Pair are then held **in the Controller process**, not in ClickHouse,
so ticket 06's block cap does nothing for it. Measured resident size for a 24-hour read:

| mesh | Controller RSS |
|---|---|
| 6 Metros | 0.29 GB |
| 18 Metros | 3.4 GB |
| 30 Metros | **9.7 GB** |

A Controller VM has 8 GB. At 30 Metros one request is enough to have the kernel kill the Controller,
and a 30-Metro mesh is not a large one. Repeating the request repeats the kill.

This is not a regression from ticket 06 — the oracle behaved this way from ticket 02, and ticket 06
deliberately left it alone so that it stayed a *naive* oracle worth checking the fast path against. The
value of the oracle is exactly that it is written the obvious way, so making it clever would defeat it.

**Blocked by:** nothing. It is independent of 06 and can land before or after it.

**Status:** ready-for-agent

**What the fix is not:** do not rewrite the oracle to be memory-efficient. Its worth is that it shares no
code with the path it checks.

Roughly, the shapes worth considering, cheapest first: keep the oracle but take it off the public
surface (a build flag, a test-only route, or a setting that is off unless a deployment turns it on);
or keep the route and refuse it above a mesh width or without whatever authentication the Controller
grows; or stream the judgement Pair by Pair so the peak is one Pair rather than the mesh. The first is
likely enough — nothing but a test has ever needed it over HTTP.

- [ ] A Controller as deployed cannot be made to hold the whole mesh's day in memory by an HTTP request.
- [ ] The tests that use the oracle to check the narrowed answer still do so, against an oracle that is
      still written the naive way.
- [ ] If the route survives in any form, a 30-Metro mesh's read stays inside a Controller VM's memory,
      with a test that says so.
- [ ] Whatever closes the route says plainly what it is for, so the next reader does not restore it as a
      convenience.

## Notes

- Found while benchmarking ticket 06; not caused by it.
- No GitHub issue was opened for this. It is recorded here only.
