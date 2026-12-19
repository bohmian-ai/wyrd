# Workspace Overview

[Interactive mock](index.html) · [Dark](dark.png) · [Narrow](narrow.png) · [Restricted and unavailable](restricted.png) · [No issues](quiet.png) · [Layout](study.css) · [Interaction](study.js) · [Shared Settings fixtures and navigation](../settings-navigation/study.js)

**C · Grouped approved.** An administrator opens Settings, sees an undelivered invitation and two deployments that cannot admit calls, then follows a link to People or Gateway Deployments. The overview is read-only. Destination pages are offline previews with illustrative values.

Approved layout C. Show every returned qualifying issue and let rows wrap. Keep the affected resource and destination together. At narrow widths stack the sections. Keep the current billing period on Usage and the last seven days on Gateway totals. Deployment admission is current state. No overview-wide date filter.

## Comparable patterns

- [GitHub security overview](https://docs.github.com/en/code-security/concepts/security-at-scale/security-overview) separates risk and coverage. Surface exceptions independently of configuration.
- [Sentry Stats](https://sentry.io/changelog/clearer-insights-into-your-sentry-data-with-our-updated-stats-page/) distinguishes outcomes. Keep failed calls and policy refusals distinct.
- [Datadog Plan & Usage](https://docs.datadoghq.com/account_management/plan_and_usage/) provides a path into usage details. Link each figure to its owner.
- [Grafana Cloud usage](https://grafana.com/docs/grafana-cloud/platform/cost-management-and-billing/understand-usage-cost/) breaks consumption down by resource. Show accepted ingress by source and current storage once across all sources. See the [approved correction](../usage/overview.png).

These are precedents for individual choices. The composition is specific to Wyrd.

## Handoff

Follow [Workspace overview](../../../spec.md#administration) and [read budgets](../../../spec.md#evidence). No new reads for presentation, per-row lookups, inspector or mutations. Use the existing bounded first pages. Needs attention includes only returned undelivered invitations, reached budgets and deployments that are not admitting calls. The sample has no reached budget. When a read fails, show unavailable. On refusal show the missing permission. Neither counts as a healthy result or generates an issue. The restricted preview pairs a missing usage permission with an unavailable GitHub read. The no-issues message is scoped to available sections.
