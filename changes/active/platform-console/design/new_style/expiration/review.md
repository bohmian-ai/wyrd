# Data expiration

[Interactive study](index.html) · [Source](study.js) · [Styles](study.css) · [Usage accuracy review](../usage/accounting-review.md)

## Wyrd today

The [existing UI](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-expiration.tsx) edits whole days or calendar months inline and clears a rule. The [server listing](../../../../../../crates/wyrd/wyrd-server/src/bifrost/expiration.rs#L153) already supplies the effective period, minimum, declared default, workspace default, deployment maximum and rule. Show only eligible tables. The examples use illustrative datasets, Browser RUM events, deployment-controlled query profiles and the two accounting tables. The accounting tables each have a 13-calendar-month minimum and declared default.

Expose the existing [workspace default](../../../../../../crates/wyrd/wyrd-server/src/bifrost/expiration.rs#L476) and [three table choices](../../../../../../crates/wyrd-spec/src/vala/expiration.rs#L375). Inherit removes the exact rule. A specific duration stores whole UTC days or calendar months. Explicit keep stores a rule with a null horizon. A deployment ceiling can still limit it. Use the [server result](../../../../../../crates/wyrd-spec/src/vala/expiration.rs#L221) when units differ or minimums bind. Clearing the workspace default restores table defaults where declared. Deployment-owned rows are read-only. A refused save preserves the old effective value.

[Forge](../../../../../../architecture/bifrost-design.md#L2235) considers existing data during later maintenance. It removes eligible whole partitions. A rule change deletes nothing immediately. Reclamation can occur later still. Shortening retention neither refunds accepted ingress nor deletes standalone files. Avoid estimated savings or exact deletion dates.

Keep one bounded page read (100 by default, 200 maximum). Fetch the workspace default in parallel if needed independently of page contents. Opening the inspector requires no row read. For table changes use the returned row. Refresh the visible page after a default change and invalidate other cached pages. Do not enumerate every table to count affected rows.

## Comparable conventions

- [Datadog](https://docs.datadoghq.com/logs/log_configuration/indexes/) shows retention on individual log indexes with a dedicated editor.
- [Grafana Cloud](https://grafana.com/docs/grafana-cloud/platform/pricing-and-usage/logs/) documents how a change affects newly written logs. Wyrd must explain its own behavior for existing partitions.
- [GitHub](https://docs.github.com/en/organizations/managing-organization-settings/configuring-the-retention-period-for-github-actions-artifacts-and-logs-in-your-organization) bounds local retention by higher-level settings.
- [Sentry](https://sentry.io/product/logs/) states a fixed log period for standard plans. This informs the presentation of read-only periods. Wyrd has no corresponding plan picker here.

## Approved layout C

[C · Inspector](c.png) is approved. It keeps other effective periods visible while explaining the selected rule. Narrow screens replace the list with the inspector.

[Workspace default](default.png) · [Read only](readonly.png) · [Dark](dark.png) · [Narrow](narrow.png)

Offline examples use fixed values and preview changes only. No policies or data are modified.
