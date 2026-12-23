# Wyrd console design system

The workbench is an authenticated developer application. Keep one dominant
work area. Put the user's selection, its evidence and a way back in view.
Describe the recorded outcome separately from execution state and delivery.
Names precede identifiers. A missing value, denial and failure look different.

## Tokens and modes

Use these semantic assignments for the console. Keep one machine-readable
token source in `palette.json`. Project it through `gen-theme.mjs` and review
both modes. Never hand-edit generated CSS or marks. Shared token generation
must preserve the documentation site's own typography and reading layout.

| Role | Light | Dark |
| --- | --- | --- |
| Workspace | #FFFCF8 | #1C1820 |
| Navigation | #FAF4EA | #151219 |
| Text | #131014 | #FAF5F6 |
| Secondary | #6B6169 | #BAB0BE |
| Link and action text | #642D66 | #E1AFFB |
| Selection | #F1E6EF | #3B2941 |
| Primary fill and text | #C5E557 and #131014 | #C5E557 and #131014 |
| Passed | #14603C | #A9DFB6 |
| Failed | #A32630 | #FF968D |

Use plum for selection and navigation, citrus for the primary action and
small active indicators. Pair every status with a word and glyph. Label
series and distinguish traces and thresholds with markers or line styles.
Keep focus visible against both the control and surrounding surface.

### The contrast contract

`palette.json` carries a `pairs` block declaring every foreground/background pairing the
applications render, with the WCAG floor for its role (4.5 text, 3.0 non-text, 7.0 where we
hold AAA). `gen-theme.mjs` asserts all of them **in both modes** and fails the token gate on
a violation. Do not lower a `min` to make a failure pass. Fix the value, or correct the pair
if the role genuinely changed.

## Type

Use Inter for controls and reading, 14px body and 19–23px headings.
Use IBM Plex Mono for machine values, identifiers, times and highlighted
code. Reserve Caprasimo for the Wyrd wordmark. Center button contents.
Keep normal table copy in the interface face.

## Workbench composition

Use a 56px rail, collapsible and resizable sidebar initially 208px wide,
48px header and 24px status line. Preserve the investigation on Back.
Keep the selected span's symbols and meaning consistent across waterfall,
graph and inspector. At narrow widths retain identity and actions and
reflow the selected content. Scroll dense data locally. Pages must fit
1280px and 1440px viewports without horizontal page scrolling.

## Workbench stack

Rust embeds the React SPA. TanStack Router owns routes and validated URL
state. TanStack Query owns remote data. Virtualize waterfall rows using
TanStack Virtual. Reuse internal Tailwind utilities and Radix wrappers,
ECharts for charts and React Flow for real graph structure. Highlight code
with the shared syntax renderer. Use semantic facts from typed server
responses. Presentation must never supply missing authorization or data.

## Building a new component

Reuse the existing internal component and semantic tokens first. Keep a
single-page component local. Maintain the shared component contract and
exports together for reusable controls. Verify keyboard use, focus,
contrast, both themes and the applicable approved visual states.

### Finding severity

A code review finding's severity has its own `--sev-*` tokens, independent of the status
and verdict tokens: severity describes a finding and is never a verdict. Every severity
badge has the same shape (2px outline, `--surface` fill, same weight) and carries its
glyph and word: critical ■, high ▲, medium ◆, low ○. The hue colours word, glyph and
outline; the `--surface` fill keeps each label at 4.5:1 in both modes on every row,
open summary and hover field.
