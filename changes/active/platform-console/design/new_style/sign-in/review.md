# Workspace sign-in

[Interactive mock](index.html) · [Source](study.js) · [Styles](study.css) · [Design decisions](../../notes.md)

## Existing behavior

The [console route](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-sign-in.tsx) reads redacted OIDC connections, login policy and tenant login methods concurrently. Retain those reads. Opening confirmation needs no new request. Treat failed method discovery as unknown. Show unavailable providers only when the deployment reports them. Password, Google and GitHub availability is informational.

The [server policy handler](../../../../../../crates/wyrd/wyrd-server/src/components/admin/identity.rs#L534) checks permission, revisions and a company browser sign-in within five minutes for either policy change. Follow the [security posture](../../../../../../architecture/wyrd-security-posture.md#L538). Show the server's unlinked count before enforcement. Matching emails cannot link identities. Existing password and social sessions end. CLI renewal through those methods stops. API key policy stays intact. An outage never restores alternatives. Turning off enforcement cannot revive prior sessions.

## Comparable UI evidence

- [Datadog](https://docs.datadoghq.com/account_management/login_methods/) groups organization login methods. Its individual overrides are outside Wyrd's controls.
- [Grafana](https://grafana.com/docs/grafana/latest/setup-grafana/configure-access/configure-authentication/saml/saml-ui/) walks administrators through settings, testing and enablement.
- [GitHub](https://docs.github.com/en/enterprise-cloud%40latest/organizations/managing-saml-single-sign-on-for-your-organization/enforcing-saml-single-sign-on-for-your-organization) allows administrators to try SSO before requiring it. Wyrd keeps its own unlinked-account behavior.
- [Sentry's public UI discussion](https://github.com/getsentry/sentry/issues/75800) describes confusion when optional and required SSO look alike. This is historical usability evidence. Spell out the current policy.

The SAML examples inform presentation only. Wyrd uses OpenID Connect for company SSO.

## Approved layout C

[Grouped sign-in](c.png) is approved. It gives each method one row and puts the policy, impact count and People link together. It uses more vertical room than B and keeps the same order [at narrow widths](narrow.png). [Dark mode](dark.png).

Use Setup in the study toolbar to step through registration, connection details, test and activation. Use the server redirect URI and a valid test of the exact candidate revision. Testing creates no session. Activation checks and discards a recovery service account key. Never repopulate secrets. Keep candidate removal and connection management separate from policy.

[Confirm enforcement](confirm.png) against the current connection and policy. Update to [required](required.png) only after success. A stale revision calls for renewed review. Expired proof calls for company sign-in and another confirmation.

The offline study uses illustrative counts, a shortened URI and fixed field values. It simulates navigation and policy changes. Destructive dialogs are previews only. No secrets, provider requests or account changes are involved.
