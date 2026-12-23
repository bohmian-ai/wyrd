# Service accounts

[Open the comparison](index.html) · [Study source](study.js) · [Styles](study.css) · [Decisions](../../notes.md)

The optional initial grant is approved. The maintainer selected C. The offline fixtures use sample custom roles and a subset of scope choices. All interactions reset on reload. No credentials are created.

## Wyrd today

The [directory](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-service-accounts.tsx#L26) pages through 100 accounts at a time. Preserve the server counts. Load access and authorized credential metadata only for the selected account, in parallel, with [bounded pages](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/server/access.ts#L75) of 50. Keep the [unselected list](list.png) free of credential lookups.

The [current form submission](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/server/access.ts#L155) omits assignments. The [Rust handler](../../../../../../crates/wyrd/wyrd-server/src/components/principals/routes.rs#L315) already validates requested grants before writing and commits account, restriction, grants and first key together. Follow the [security posture](../../../../../../architecture/wyrd-security-posture.md#L100) and preserve the [account actions](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/settings/AccountDrawer.tsx#L161).

## Comparable workflows

- [Datadog](https://docs.datadoghq.com/account_management/org_settings/service_accounts/) lets admins assign roles during creation and shows the application key once.
- [Grafana](https://grafana.com/docs/grafana/latest/administration/service-accounts/) groups multiple tokens under one service account with shared access.
- [GitHub Apps](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/managing-private-keys-for-github-apps) lets operators overlap keys during rotation.
- [Sentry](https://docs.sentry.io/api/guides/create-auth-token/) supports organization-owned automation through internal integrations with explicit permissions.

GitHub and Sentry are adjacent examples. The pane arrangement is a Wyrd design choice.

## Approved layout

Choose **Provisioning** for a filled example or **New service account** for a blank form. In C, restrict support-worker to the support-api Service family across releases. Separately grant gateway_consumer on the support deployment. Only the assignment supplies gateway:invoke. A family conflict preserves input without creating an account. A [credential administrator](limited.png) without tenant administration can create an unassigned account.

Show the [initial key](issued.png) once. To [rotate](rotate.png), issue an additional key, update the workload, verify use and explicitly revoke the old key. Never imply a key is safe to revoke from a last-used timestamp alone. Keep secrets out of URLs, caches and history.

Reuse the grant preview for one role and one scope. Show only that assignment’s contribution. Block empty grants. Only direct assignments offer removal. Require a reason for suspension. [Suspended accounts](suspended.png) cannot authenticate or issue keys. Preserve capability checks for each action.

[Dark theme](dark.png) · [Narrow inspector](narrow.png)
