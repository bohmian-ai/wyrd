# Dashboard discovery

[Interactive study](index.html) · [Narrow layout](narrow.png)

## Find the checkout release dashboard

In C, choose **checkout** in the sidebar and turn on **With archived**. The filtered list includes a retired migration dashboard. Search for releases and open Checkout releases. After returning, its shortcut moves to the top of Recently opened. The list stays ordered by last save. New dashboard starts a private draft.

The maintainer selected C. Preserve the service selector in the toolbar when the sidebar is collapsed. Keep archive status separate from access. Use the existing session-scoped Recent history, with the same identity teardown rules as the shell. Keep search and the last-saved order when returning from a dashboard. The dashboard workspace remains a separate decision.

## Evidence and scope

[OpenObserve](https://openobserve.ai/docs/user-guide/analytics/dashboards/manage-dashboards/) provides scoped dashboard search. [Datadog](https://docs.datadoghq.com/dashboards/list/) uses a searchable table. [Grafana](https://grafana.com/docs/grafana/latest/visualizations/panels-visualizations/visualizations/dashboard-list/) supports recently viewed dashboards. Wyrd can use its existing Service family association to narrow a list. The study adds no folder or favorites model.

- [The existing list contract](../../../../../../crates/wyrd-spec/src/analytics.rs#L1094) supports kind, service family, archive inclusion and a cursor. [Summary fields](../../../../../../crates/wyrd-spec/src/analytics.rs#L966) cover the table. [The current host](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-observe-dashboards.tsx#L18) already pages permitted metadata by last save. Keep Older available whenever a cursor exists, including after a short or empty page. Display only the number shown.
- Title search across pages is proposed. It requires a server-side filter on the authorized list before pagination. Do not download all pages. The mock uses local service names. A complete service picker needs an authorized source of choices independent of the current page. Do not infer a complete list from one result page.
- Gallery thumbnails are illustrations. Accurate previews would require additional layout metadata or stored previews. None of the alternatives should execute a dashboard or fetch a definition per row. Discovery uses metadata only. Bifrost panel queries belong to dashboard execution.
- All interactions are local. The sample uses 20 visible records per mock page to demonstrate pagination. Opening a result stops at a selection confirmation. Draft creation, searches and recent history reset on reload. No access checks or changes to stored dashboards occur.
