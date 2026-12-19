# Verify chart review

[Interactive mock](index.html)

The review question is whether the increase around 14:43 reflects more executions, more failures, or both.  The mock's A/B/C switch is a review aid.

Measured in Chromium at 1440 × 900 with the study controls hidden, sidebar open, one line of WHERE and 36px rows. The 1,513 executions are illustrative. Of 28 executions at 14:43:00–14:43:30 UTC, eight failed. No rate increase should be inferred from the height of a count alone.

## Agreed treatment

Use B for Verify. Align the time axes and label each scale. Always start counts at zero. The lower chart shows a subset of the upper chart. Both use the existing per-verdict buckets. Keep By Verifier as an independent ranked result. No additional analytical reads are needed. If a single verdict is selected, show one count series to avoid duplicating the same values or showing an irrelevant empty failure chart.

- Reserve plum for overall volume and ranks. Use red for failed, green for passed, amber for inconclusive and muted gray for no verdict. Reinforce color with text, position and symbols. Keep citrus for primary controls.
- Use 12px Inter ticks, 13px legend text and a 20px summary. Use subdued horizontal rules and one shared cursor. Display the bucket interval and zone, exact time bounds, counts and total on hover or keyboard focus. Highlight only matching visible rows. Never fetch or navigate on hover.
- Keep [the agreed range and empty-bucket behavior](../../ui-architecture.md#agreed-chart-zoom). Charts share the server interval. Drag once to change the whole page range on release. Keep the picker and Back available. For Observe, count matching spans in the trace histogram, and label distinct traces separately. Keep latency and rate gaps when samples or denominators are missing.
- In the mock, use D for theme, the chevron to hide a chart, or drag across a plot. Focus the plot and use arrow keys to inspect, Enter to start and finish a range, Escape to cancel. The sample uses UTC and a local fixture for range selection. It simulates time buckets, history and filtering. The original shell controls, live ingestion, Monaco and server validation remain illustrative.

## Precedents

[Linear Insights](https://linear.app/docs/insights) links chart and table highlighting. [Sentry's chart zoom](https://github.com/getsentry/sentry/blob/ea0570d1227efdfbe4bc56db68c49f893b625335/static/app/components/charts/useChartZoom.tsx) coordinates selected dates with page filters. [OpenObserve Logs](https://openobserve.ai/docs/user-guide/data-exploration/logs/logs/) lets users hide the histogram. [Logfire Live](https://pydantic.dev/docs/logfire/observe/live/) shows matching span counts with trace-list context. Wyrd uses the separate failure chart to make rare failures easier to spot.
