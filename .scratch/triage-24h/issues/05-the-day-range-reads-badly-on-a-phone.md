# 05: The day range has to read on a phone, and its chips have to mean something

**What to build:** the 24-hour range laid out so it reads at phone widths and so nothing on it looks like a measurement it is not.

Rendering the page showed three faults that the tests could not see, because they read markup rather than layout.

At 390 pixels the Episode's title and its times sit on top of each other, so the Pair's name is unreadable. The sentence explaining the Episode wraps to about one word per line, turning two lines into twenty. The day strip runs past the edge of the screen with nothing to scroll it, so the end of the day cannot be reached at all.

At desktop widths the severity chip is a pill about two fifths of the page wide. A long coloured bar next to a time span reads as a measurement of something — duration, or how bad it got — and it measures nothing. It also squeezes the title, so a Probe Episode's name breaks into three stacked lines.

The browser harness that exists for exactly this, and runs every page at three phone sizes, never sees this view: its page list stops at the Now range. Adding the day range to that list is the part that stops this happening again.

**Blocked by:** 04.

**Status:** resolved

- [x] At the three phone widths the harness already uses, no part of the day range overflows the screen unless something scrolls it on purpose.
- [x] An Episode's title, its state and its times stay apart and readable at every width.
- [x] The sentence explaining an Episode reads as prose at phone width, not as a column of single words.
- [x] The severity chip is sized so it cannot be mistaken for a measure of how long or how bad an Episode was.
- [x] A Probe Episode's title fits on one line at desktop width.
- [x] The browser harness renders the day range alongside the other pages, so a later change that breaks its layout fails a test.
- [x] Nothing the Now range shows changes, and every existing test still passes.

## Answer

CSS and test-harness change only: `src/theme.css` (the `.epi` block) and
`tests/browser/ui.js`. The markup in `src/episodes_html.rs` is untouched, so
every screen-reader sentence, glyph, `data-*` attribute and `title` ticket 04
built is as it was, and the HTML of the Now range is byte-identical (the rules
changed are all under `.epi` and `.triage.day`, which only the day range uses).

**The cause, for the next reader.** An Episode's `<summary>` is a three-column
grid (`auto 1fr auto`), but only the chip, the title and the times were given a
column. The explanation sentence (`span.how`) had none, so it fell into column
one, the *chip's* column. That column is `auto`, so it grew to the sentence's
`max-content` (80ch) at desktop, and the chip, stretched to fill it, became a
pill two fifths of the page wide. At phone width the same column was starved
instead, so the sentence wrapped one word to a line and the title was pushed
into column two on top of the times. The strip and the axis span the whole grid, so
they were as wide as that runaway column made it, which is what overran the
screen.
The Now range has no loose item in its `<summary>`, so it never showed this.

**What was changed**

- Every item of the Episode summary is now placed by hand. At phone widths
  there are two columns: the chip and the title on one row, then the times, the
  score line, the explanation, the strip and its axis, each the full width.
  From 701px the times move up beside the title and the score line and
  explanation indent to the title, in a fixed 8rem chip column so titles line up
  down the page. The chip sits at its own width (`justify-self:start`).
- The times may wrap at phone width (`white-space:nowrap` only from 701px up),
  the explanation has no margin or column of its own to be squeezed into, and
  the title can break anywhere rather than overflow.
- `.triage.day` had cancelled `<main>`'s side padding, so the Window line and
  the controls touched the screen edge. The page now keeps `<main>`'s padding
  and the Episode list drops its own, so the day range lines up with the other
  pages.
- Not changed: the strip. It still draws 96 marks across the width available.
  At 390px a mark is about 3.5px wide, so its glyph is clipped and it reads as a
  texture: filled against outlined, dashed, dotted and the colour still tell
  the states apart, and the full list is in the `title` of each mark and the
  sentence for a screen reader, but the glyphs are not legible on a phone. A
  strip that scrolls sideways at about 12px a mark would make them legible, at
  the cost of showing a day in three screens. That is a design choice for the
  user, not a defect; it is recorded here and not done.

**The harness.** `/triage?range=24h` is in `PAGES` in `tests/browser/ui.js`,
right after `/triage`, so it runs at all three phone widths with the existing
overflow, viewport and tap-target checks. `browser.rs` already scripts two bad
Pairs, so two Episodes (`ams -> lhr`, `ams -> fra`) are listed; nothing extra is
seeded. A new check on that page fails if no Episode is listed, if an Episode's
chip, title, times, score line, explanation or strip overlap, if the
explanation is narrower than 200px, if a chip is wider than 180px, or (from
the duo width up) if a title wraps. Run against the old CSS it fails at all
three widths: overflow of 80 to 110px, explanations squeezed to 61 and 117px,
titles four lines tall.

**What the screenshots showed**

At 390px before: the Pair name sat under the "Started" line, the explanation
was a column of one to three words per line, the strip ran off the right edge
and the page was 8,552px tall (at 2x). After: the chip and title share a row,
the times, the score line and the explanation are three separate readable
lines, the strip fits, and the same page is 5,178px tall. At 1280px before: a
chip about 600px long, "lhr is Stale" and "sjc: 4 Pairs bad" on three
lines each. After: a chip of its own width (the same size as on the Now
range), every title on one line, times at the right.

`PHONE_OVERFLOW` before: `["SPAN.since right=498","SPAN.meta right=498","OL.strip day right=498","LI.unreachable whole right=392", ...]`.
After: `[]`.
