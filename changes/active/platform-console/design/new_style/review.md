# Approved console styling

[Open the reference gallery](index.html) · [Decision record](../notes.md)

Keep the product rail, workspace sidebar, single work surface and
status line. Use [Linear’s approach to hierarchy](https://linear.app/now/how-we-redesigned-the-linear-ui)
to quiet the shell. Follow [Sentry’s issue detail](https://docs.sentry.io/product/issues/issue-details/)
and the supplied references for a header that identifies the failure,
a trend above the table and a contextual inspector. Keep the investigation
on its own URL. A second overlay would obscure the evidence being compared.

- **Verify.** Use 36px rows with 14px type. Place the distribution and ranked Verifiers
  together and move facets into the existing sidebar. The chart gets more
  horizontal room at the cost of sidebar space for Recent and filters.
  At 1440 × 900 the compact study fits 14 complete rows versus 8 with 54px
  context rows. Use a second line only when the added information varies
  enough to help people distinguish records. Keep exact Card versions
  accessible in compact mode when the results span multiple versions.
- **Execution.** Lead with the failed requirement count. Keep node selection
  and source evidence visible together. Use the right pane for the rule,
  explanation, original reply and citations. Distinguish a completed execution
  from its failed verdict. Keep highlighted source text readable.
- **Trace.** Sentry’s AI span inspector makes model, latency and conversation
  easy to compare. Use it beside Wyrd’s shared time axis so overlapping spans
  stay legible. Preserve the Graph view. Reduced controls in these studies
  do not change feature scope.

## Type and color

The [new kit](brand/brief.md) specifies a marketing system. Use its bundled
Inter regular and bold for controls, 14px body text and 19–23px headings.
Use IBM Plex Mono
for identifiers, timestamps and code. Use Caprasimo for the wordmark only.
Keep Fraunces on editorial surfaces. Avoid running entire tables in monospace.

| Role | Light | Dark |
|---|---|---|
| Workspace / navigation | #FFFCF8 / #FAF4EA | #1C1820 / #151219 |
| Text / secondary | #131014 / #6B6169 | #FAF5F6 / #BAB0BE |
| Action text and links / selection | #642D66 / #F1E6EF | #E1AFFB / #3B2941 |
| Primary action | #C5E557 with #131014 | #C5E557 with #131014 |
| Passed / failed | #14603C / #A32630 | #A9DFB6 / #FF968D |

The dark work surface and intermediate tones are console extensions
to [the supplied palette](brand/tokens.css). Keep plum in navigation and
selections. Reserve citrus for the primary action and small active indicators.
Use words and icons alongside verdict colors. The rail explores a two-tone
version of the existing mark. No production brand asset has changed.
