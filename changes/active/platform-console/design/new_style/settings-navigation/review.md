# Settings navigation

[Interactive mock](index.html) · [Dark](dark.png) · [Narrow](narrow.png) · [Styles](study.css) · [Interaction](study.js)

**C · Dividers approved.** Open Settings, find the undelivered invitation and follow it to People. Select Account, then use Settings to return to Workspace overview. Change the layout to compare the same destination. The offline study uses sample data, a Settings-only jump preview and destination excerpts. Only the navigation is up for selection. The overview composition and destination pages remain separate decisions.

Use the approved grouped navigation. Keep the two visible scope headings and use a single level of links. Preserve semantic group names for assistive technology. Keep the current destination visible when the sidebar collapses through the breadcrumb. On narrow displays use the shell toggle.

## Evidence

- [Sentry routes](https://github.com/getsentry/sentry/blob/master/src/sentry/web/urls.py) distinguish account and organization settings. This supports the scope distinction and makes no claim about exact sidebar styling.
- [Datadog Organization Settings](https://docs.datadoghq.com/account_management/org_settings/) groups organization access, including roles and service accounts. Wyrd places People, Roles and Service accounts together.
- [Grafana preferences](https://grafana.com/docs/grafana/latest/administration/organization-preferences/) distinguish user, organization and server scope. Keep platform administration separate.
- [GitHub organization roles](https://docs.github.com/en/organizations/managing-peoples-access-to-your-organization-with-roles/using-organization-roles) live under Access in a left sidebar.

## Rebuild handoff

Settings opens Workspace overview. Tenant switching stays in Account. Keep Settings at the foot of the rail. Gateway owns its pages. GitHub remains under Integrations. Reuse the shared Jump to and Recent controls in production.

No navigation reads or counts. The read-only overview links to owning pages. The restricted fixture shows a denied Usage read separately from an unavailable GitHub read. Neither contributes an alert or a false zero. Navigation selection grants no access. Preserve independent server authorization.
