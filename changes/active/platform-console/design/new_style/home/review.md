# Home

[Interactive mock](index.html) · [Dark](dark.png) · [Narrow](narrow.png) · [Services unavailable](partial.png) · [Saved empty dashboard](empty.png) · [Styles](study.css) · [Interaction](study.js)

**C · Side by side approved.** The viewer opens Northstar, spots four failed refund-window executions and sees support-desk leading the Service error list. Open the repeat count to choose an execution. The two lists share a time range. Their proximity does not establish causality.

Approved layout C. Stack failures, Services, charts and inventory in that order on narrower screens. Keep exact version and execution destinations accessible when text truncates.

## Evidence

- [Sentry](https://sentry.io/changelog/issue-priority-ga/) puts actionable issues first. Wyrd keeps its existing recency order and grouping. No inferred priority.
- [Datadog](https://docs.datadoghq.com/tracing/services/service_page/) puts volume, errors and latency together. Wyrd uses operations, errors, error percentage and approximate p95.
- [Grafana](https://grafana.com/docs/grafana/latest/administration/user-management/user-preferences/) lets viewers choose a Home dashboard. Wyrd keeps its dashboard choice within the charts section.
- [GitHub](https://docs.github.com/en/account-and-profile/reference/personal-dashboard) keeps recent activity bounded and links to repositories. Wyrd links recent registrations to exact Card versions.

## Handoff

Preserve [Home selection](../../../spec.md#investigation), [viewer selection](../../../../../../architecture/wyrd-design.md#L3363), [existing grouping](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-home.tsx#L397) and [read budgets](../../product-reads.md#home). Open the four independent sections together. With starters the total is five HTTP requests and five Bifrost statements in two waves each. Avoid per-row lookups. Charts cover the authorized population independently of the newest ten failures and up to twelve Services. The inventory includes prereleases and ignores the range.

Resolve the selection once. Run starters only when unset. A refused selection or saved empty layout runs no charts. Preserve revision conflicts, retry without duplicate creation, reset and removal. Show loading, refused, failed and empty sections separately. Keep rankings if only trends fail. A failed read cannot imply zero failures.

This offline study uses simulated ranges and local chart removal and reset. The comparison toolbar simulates a failed Service read. Destination links preview sibling studies with their own sample data. The rebuilt page must carry the exact execution, result, Service query, Card kind or version into the destination.
