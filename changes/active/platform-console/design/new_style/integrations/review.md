# Settings → Integrations

[Interactive mock](index.html) · [Source](study.js) · [Styles](study.css) · [Approved GitHub detail](../github-integration/review.md)

## Wyrd today

The [directory](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-integrations.tsx) reads a single GitHub connection. The [detail route](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-integrations-github.tsx) shows the installation and repository inventory alongside Wyrd registration. The [association](../../../../../../architecture/wyrd-security-posture.md#github-app-association) stores no credentials. Deployment operators supply the GitHub App secrets. Tenant administrators grant repository access on GitHub. Sign-in providers and notification credentials retain their existing owners.

## Evidence

- [Datadog](https://docs.datadoghq.com/integrations/github/) takes admins from an integration tile into GitHub App configuration.
- [Grafana Cloud](https://grafana.com/docs/grafana-cloud/observe-and-act/monitor-infrastructure/integrations/integration-reference/integration-github/) uses Connections to find GitHub and then configure monitoring.
- [GitHub](https://docs.github.com/en/apps/using-github-apps/reviewing-and-modifying-installed-github-apps) owns repository selection, suspension and uninstallation through installed App settings.
- [Sentry](https://docs.sentry.io/product/releases/setup/release-automation/) makes connected repositories visible under organization integrations.

## Approved entry C

[C · Direct](c.png) opens the approved GitHub view with the current Settings shell. Recommend C while GitHub is the only service listed. Revisit a directory when administrators have a choice of integrations to manage.

Point Integrations, Review and Overview at the same destination. Reuse the detail read sequence directly, without a preceding directory fetch. An authorized connected visit loads Card metadata up front even when someone only wants connection status. Keep Overview as the status shortcut. A denied or unconfigured connection reads no Cards.

[Connect](start.png) · [Disconnect](confirm.png) · [Dark](dark.png) · [Narrow](narrow.png)

The study uses local sample data and the existing GitHub study renderer. Provider actions are previews. No installation changes are sent.
