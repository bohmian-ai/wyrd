# Browser RUM review

[Interactive mock](index.html) · [Narrow screen](narrow.png)

## Which screen should open first?

The maintainer selected C for a fresh visit. Honor explicit links to a session, error or performance view. Wyrd [already has these tabs](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/rum-host.ts#L19) and currently defaults to Sessions. Only the landing view and presentation are under review. All three examples keep application and ingestion window across tabs. Changing either resets the selection.

[OpenObserve](https://openobserve.ai/docs/user-guide/data-exploration/rum/performance-monitoring/) separates performance and error investigations. [Datadog RUM Explorer](https://docs.datadoghq.com/real_user_monitoring/explorer/) scopes exploration by application. The shared axis and dock follow the approved Wyrd Observe designs.

## Investigate checkout

1. On Performance, hover over the aligned trends. Largest Contentful Paint (LCP), Interaction to Next Paint (INP) and Cumulative Layout Shift (CLS) have different units and measured populations. Compare their timing. Counts next to p75 values show how many views contributed.
2. Select **/checkout** and open the first session. The bottom dock preserves all session columns. The right dock keeps more events visible. The selected session shows two views and ten events.
3. Follow Open trace. The checkout returned HTTP 200 after a retry. Go Back and select Inspect error. The browser still failed while displaying the total. A successful server response alone cannot establish that the user saw a confirmation.
4. In Errors, open the TypeError group and select the first occurrence to view resolved frames. The next occurrence illustrates an unmatched source map. Session counts are estimates. The occurrence is an exact record.

## Boundaries

Use the existing [Browser RUM contract](../../../../../../architecture/wyrd-design.md#browser-rum) and [explorer](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-rum.tsx). One application and an absolute ingestion interval scope each read. Keep reported sampling visible, including a range if it varies. The observed time covers the selected window only. Show original frames only when authorized and resolved. Keep failed performance sections distinct from zero or missing data.

Only load requested sections. Performance already returns both rankings, so switching them is local. Its seven statements run at most four at once. Sessions, timeline events, error groups and occurrences retain their existing 50-item cursor pages. Follow only recorded trace relationships.

The standalone study uses synthetic samples, local paging and example mappings. It illustrates navigation and orientation preferences. It does not query telemetry, resolve source maps, enforce permissions or implement durable deep links. On narrow screens the table scrolls horizontally with its first column pinned.
