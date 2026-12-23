# Settings → Usage

[Interactive mock](index.html) · [Mock data and controls](study.js) · [Styles](study.css) · [Overview preview](overview.html)

## Current behavior and proposed changes

The [existing route](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-usage.tsx) requests one UTC calendar month at daily granularity with usage:read. Keep the current month and two previous choices, chart and table, source visibility, CSV of daily source buckets, freshness, and partial-day indication. Changing the month reads one report. Switching views, toggling sources or exporting the loaded buckets needs no additional read. The legend affects the chart only.

[UsageReport](../../../../../../crates/wyrd-spec/src/usage.rs#L333) and [the architecture](../../../../../../architecture/wyrd-design.md#L404) distinguish three measures.

- Accepted ingress counts logical bytes once, split by the seven server sources. Preserve source order, exact bytes and the coverage boundary. Show no data before accounting or retained history, and distinguish an access refusal or failed read from measured zero.
- Storage now includes Bifrost files and standalone objects across all periods. Standalone bytes are a subset. Preserve this snapshot when reading a previous period. [Approved correction](overview.png) separates the workspace total from ingress by source without changing the approved layout or adding reads.
- Standalone storage time measures object size over the portion of its lifetime within the selected period. Display GiB-months using the full UTC calendar month as denominator.

Proposed additions to the current page use fields the server already returns. Show the [monthly estimate](../../../../../../architecture/bifrost-design.md#ingress-accounting) only when present. Preserve server currency and exact amounts for detail. Mark provisional values independently. Distinguish a known zero from unknown charges. Show “No pricing configured” without a monetary estimate when rates are absent. No client-side pricing, predicted invoice, per-source charge, quota, inferred compression ratio or model spend. A past month can still be provisional.

## Comparable UI evidence

- [Datadog Usage Details](https://docs.datadoghq.com/account_management/plan_and_usage/usage_details/) offers time graphs by category and CSV download.
- [Grafana Cloud Usage](https://grafana.com/docs/grafana-cloud/platform/cost-management-and-billing/understand-usage-cost/) connects resource consumption to costs for the billing period.
- [GitHub Metered usage](https://docs.github.com/en/billing/how-tos/products/view-productlicense-use) pairs a filtered chart with downloadable details.
- [Sentry Stats](https://sentry.io/changelog/clearer-insights-into-your-sentry-data-with-our-updated-stats-page/) distinguishes accepted events from other outcomes. Wyrd measures accepted bytes. Preserve that unit and scope.

## Approved layout C

[C · Right column](c.png) is approved. It keeps the [daily chart or table](table.png) next to the period figures and fits all source descriptions below the chart at desktop width. The table can scroll horizontally. On [narrow screens](narrow.png) summary panels follow the breakdown. [Dark mode](dark.png).

The priced example uses the [Individual fixture](delivery-plan.md#2-prices-plan-data-and-midmonth-changes) with a UTC anniversary on the first at midnight. The three report months align with the sample cycles only. In December, November and October the known ingress totals are 22,400,000,000, 32,032,000,000 and 27,776,000,000 bytes. At $15 base plus $1/GiB above 25 GiB the estimates display $15.00, $19.83 and $15.87 before tax. Standalone capacity is included. Other anniversary dates require the subscription owner’s cycle data, never a calendar estimate as a substitute for an invoice.

All figures are fictional. Hover or focus a day, change months, switch views and export sample CSV. The study selector changes report availability. The approved Overview correction now uses the shared Settings sample. See the [usage accuracy review](accounting-review.md) before using charge estimates.
