# 32: Pair histograms offer 2h/24h history and an enlarged view

**What to build:** The histograms opened by clicking a source/destination box
(for example, `sao <> atl`) currently show only two hours of history. Add a
toggle that selects either 2 hours or 24 hours of history, and a zoom icon that
opens a larger version of the graph.

**Blocked by:** —

**Status:** resolved

- [x] A person viewing a Pair's histograms can switch between 2h and 24h of
      history.
- [x] The selected range is reflected in the graph and its accessible controls.
- [x] Each histogram has a clearly identifiable zoom icon that opens a larger,
      readable version of that graph.
- [x] The enlarged graph can be dismissed without losing the Pair context.
- [x] Loading, empty and error states remain understandable at both ranges and
      in the enlarged view.
- [x] Automated tests cover the new range selection, API behaviour and enlarged
      graph interaction, including keyboard accessibility.

## Answer

Implemented the confirmed design in the Controller:

- `range=2h` and `range=24h` select 120 or 1,440 one-minute Windows. The span
  ends at the selected historical Window, drives every protocol graph, Probe
  health, Rebuilds and lost-Ping reads, and is part of the Pair read-cache key.
  Missing `range` keeps the old 2h behaviour; unsupported values return 400.
- A shared segmented control is rendered in the Pair panel. Mesh/protocol
  changes, historical-Window links and forms, Swap direction, the other Mesh,
  Close, and Matrix-cell links retain the selected range. Fresh URLs default
  to 2h; no browser-side preference is stored.
- Every RTT/loss and STAMP delay-change figure has a 44px zoom control. Its
  hash-addressed modal names the Pair, repeats the range control, enlarges the
  same SVG without adding a second copy of the graph to the HTML payload, and
  supports close, Escape, browser Back and backdrop dismissal. Keyboard focus
  is trapped in the modal and returns to the originating zoom icon.
- The 24h graphs retain every Window and show start/midpoint/end UTC dates and
  times on two lines to avoid overlap. The 2h graphs keep compact start/end
  labels. Empty states and captions use the selected span.

Validation on the finished tree:

- `cargo test --locked -p pingmesh-controller` passed in the Linux test
  container, including the required Playwright browser suite.
- `cargo test --workspace --lib --locked` passed.
- `cargo clippy --workspace --all-targets --locked -- -D warnings
  -A clippy::collapsible-if` passed. Running without that exclusion still
  reports the pre-existing `collapsible_if` at `crates/controller/src/traces.rs:771`;
  no issue-32 code has a Clippy finding.
- Playwright exercised range changes, 1,440-point graphs, enlarged sizing,
  focus containment/return, Escape, Back, backdrop and close behaviour at 360,
  390 and 540 CSS pixels. Screenshots at all three widths were reviewed; the
  two-line UTC labels do not overlap and the modal is wider than the inline
  graph. Temporary screenshots were removed after review.

### UI review follow-up: caption-sized SVG labels

The first review PDF exposed proportional SVG typography: at a 1440px desktop
viewport the axis labels measured 40.5px against a 13px caption. The modal now
compensates each SVG label by its actual screen transform, so the plot enlarges
while axis and UTC labels track the caption size, including after resize.
Playwright checks the measured on-screen sizes at 360, 390, 540 and 1440 CSS
pixels. The full Controller suite passed again after the fix.

Three-page before/after review artifact:
`artifacts/pingmesh-pair-ui-before-after.pdf` (regenerated with the corrected
label sizing and visually checked).

## Comments

Created from the user request on 2025-12-23.

Design confirmed through three AskUserQuestion rounds:

- One panel-wide `range=2h|24h` choice covers graphs, Probe health, Rebuilds,
  and lost Pings. A missing range remains the backward-compatible 2h default.
- The 24h view retains all 1,440 one-minute Windows and ends at the selected
  historical Window, not necessarily the current one.
- A shared segmented control appears in the Pair panel and in each enlarged
  graph. Pair and Matrix navigation propagates the selection in URLs; fresh
  URLs without a range use 2h. No cookie or local-storage preference is added.
- Every graph gets a keyboard-accessible zoom icon. Its hash-addressed modal
  repeats the range control, has a 44px close target, supports close, Escape,
  browser Back and backdrop dismissal, and returns focus to the zoom icon.
- The 24h graphs show adaptive UTC start/midpoint/end labels, with dates where
  needed across a day boundary; 2h keeps compact start/end labels.

Confirmed test seams: HTTP `/api/pair` and `/pair` tests cover range parsing,
model spans, navigation and markup, but not actual focus or responsive layout.
Playwright covers modal keyboard/focus and mobile layout, but not ClickHouse
query correctness. Implementation is test-first at those existing public seams.
