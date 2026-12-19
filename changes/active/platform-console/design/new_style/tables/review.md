# Verify table review

[Interactive mock](index.html)

Find the first three failures. Did the same Verifier fail on one or two versions of the Agent? In this fixture, policy-check v1.3.0 failed against both support-agent v2.4.0 and v2.3.9. This is why the order of the first three columns matters.

Counts are complete rows at 1440 × 900, with review controls hidden, shell C open, one line of WHERE and both charts visible. Each image above the fold uses the same records, filters and sort order.

## Agreed Verify layout

Use B for Verify. Each 36px row leads with verdict, Verifier and Card, including both exact versions. Sort newest first by default. Chronological logs keep time first. The trace waterfall retains its specialized layout.

- Use Inter 14px for names, 13px for controls and status, 12px for secondary versions and IBM Plex Mono 13px for IDs and times. Keep durations right aligned with tabular numbers. Avoid truncating exact versions in the default desktop layout.
- Show verdict with a symbol and word and mark failures at the left edge. Completed describes execution status. It can accompany a failed verdict. Preserve no verdict and inconclusive as distinct outcomes.
- Keep column labels sticky. Make supported sorts explicit, show the direction and sort the full population with stable ties. Use a Columns menu for visibility. Drag a divider or focus it and press Left or Right to resize. Keep resizing local. Avoid selection checkboxes without a bulk action.
- Use subtle linked hover across the chart and table. Keyboard focus uses a stronger highlight. Open the execution page by clicking a row or pressing Enter on its link. Back returns to the same window, ordering, page, scroll position and focused row. Preserve existing Verifier and Card destinations as distinct links in production.
- Use the [agreed 50-row cursor contract](../../ui-architecture.md#verify-read-contract-and-budgets). Reuse the summary total when available. Do not require a separate count. On phones, prioritize outcome, Verifier and time. The selected detail exposes exact Card and Run information.

## Comparison with existing products

| Product | Verified convention | Wyrd application |
|---|---|---|
| [Linear](https://linear.app/docs/display-options) | Display options control visible properties, grouping and order separately from filtering. | Changing visible columns preserves the query. |
| [Sentry](https://docs.sentry.io/product/trace-explorer/) | Sample tables support adding attributes and sorting from headers. | Place sorting in headers and column choices next to the results. |
| [OpenObserve](https://openobserve.ai/docs/user-guide/data-exploration/traces/traces/) | Trace lists support timestamp and duration sorting, configurable columns and page controls. | Keep explicit Previous and Next and server-authorized sort fields. |
| [Logfire](https://pydantic.dev/docs/logfire/observe/live/) | Selecting a span exposes its details alongside the trace. | Keep the selection visible in the trace inspector. Verify continues to open a full execution page. |

## What the mock covers

Use D for theme, Columns to change fields, and Time or Duration to sort. Focus a Verifier and use Up or Down, Enter, then Back. The fixture simulates paging, duration, versions and selection locally. The execution destination is a summary for return-navigation review. Scope controls, arbitrary SQL, Live, independent Card links, saved preferences and full execution evidence are outside this prototype. The proposed durations and sorts require confirmation against the final typed endpoint. No production query or read budget changed.
