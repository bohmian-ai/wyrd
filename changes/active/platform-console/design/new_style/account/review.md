# Account

[Interactive mock](index.html) · [SSO](sso.png) · [Key editor](create.png) · [No keys](empty.png) · [Switch](switch.png) · [Dark](dark.png) · [Narrow](narrow.png) · [Styles](study.css) · [Interaction](study.js)

**C · Grouped approved.** Check which workspace owns a key, inspect its permissions and expiry, then open Create key. Switch to the SSO fixture to see a single signed-in workspace with recovery email disabled independently. The offline study uses sample metadata and illustrative dates. Dialogs never issue credentials, submit passwords, send email or change sessions. Revoke changes the sample list until reload.

Approved layout C. Use dialogs for focused changes, with a separate confirmation for revocation. Preserve a newly issued secret only for its one-time display. The mock shows an inert placeholder. The illustrated checks represent an in-progress selection. Require the user to choose permissions deliberately.

## Recovery email · C approved

[Open the dialog](index.html?recovery) · [Set email](contact-start.png) · [Check inbox](contact-c.png) · [Enter code](contact-code.png) · [Verified](contact-verified.png) · [Sign in again](contact-recent.png) · [Expired or wrong browser](contact-expired.png) · [Dark](contact-dark.png)

Use the link in the initiating browser or choose Enter code to paste the emailed proof there. The preview simulates verification with sample data. [Recent sign-in](index.html?recent), [expired link](index.html?expired) and [successful link](index.html?verified) are separate fixtures.

## Evidence

- [Sentry](https://docs.sentry.io/api/auth/) keeps scoped personal tokens in Account settings.
- [Datadog](https://docs.datadoghq.com/account_management/api-app-keys/) distinguishes personal and service access. Keep service credentials under Service accounts.
- [GitHub](https://docs.github.com/en/authentication/keeping-your-account-and-data-secure/managing-your-personal-access-tokens) makes expiration and permission choice explicit.
- [Grafana](https://grafana.com/docs/grafana/latest/administration/user-management/user-preferences/) groups profile management and organization switching within the user experience. Wyrd lists only workspaces with browser sessions.

## Handoff

Preserve [Account](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-account.tsx), [recovery](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/settings/RecoveryEmail.tsx) and the [credential rules](../../../../../../architecture/wyrd-security-posture.md#L261). The profile is read-only. Show password changes only for local passwords. Recovery depends on email discovery. Verifying a replacement address notifies the old address. Personal key creation needs a human sign-in within five minutes, a name, 1–365 days and at least one permitted scope. Preserve the 30-day default. Current grants and the selected ceiling both apply. Key pagination reads the requested metadata page alone. Layout adds no reads.

Preserve [Account switching](../../../spec.md#runtime) with multiple signed-in workspaces, server validation, stale-session refusal, destination Home and independent tabs. No shell discovery in this study. This visual choice does not settle the separate sidebar switching question. Clear sensitive dialog state on identity changes. Keep service principals out of personal key management.
