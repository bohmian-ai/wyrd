# Settings → Secrets

[Interactive study](index.html) · [Fixtures and interaction](study.js) · [Styles](study.css) · [Decisions](../../notes.md)

## Wyrd today

The [Settings route](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-secrets.tsx#L143) combines four independently authorized metadata reads in parallel. The Gateway view already includes deployment names. Preserve each source’s paging and errors. Opening a loaded row or confirmation costs no further reads. A Gateway deep link outside the current page can require one additional lookup by name. Only show rotation dates supplied by the owner. A dash indicates unavailable metadata.

| Source | Actions when authorized |
| --- | --- |
| Gateway | Add a managed provider key. Replace or renew encryption for active managed keys. Revoke active keys permanently. Update environment or external values at their source. |
| Notification connections | Replace the credential using the existing Slack, PagerDuty or HTTP scheme. Renew encryption separately. Use the [approved connection terminology](../../notes.md#L335) for the current Operator connection owner. |
| Company SSO | Return to Sign-in to stage and test a replacement. Renew encryption in place. Exclude public clients. |
| Trusted issuers | Replace a workload issuer client secret or renew encryption. Only list issuers with secrets. |

The [stored secrets contract](../../../../../../architecture/wyrd-security-posture.md#L1548) keeps values write-only to administrators. Replacement supplies a new value. Encryption renewal keeps the value and changes its data encryption key. [Revocation](revoke.png) prevents new Gateway calls through the key. List all affected deployments before confirmation. Service account API keys remain under Service accounts.

## Vendor evidence

- [Datadog Connections](https://docs.datadoghq.com/actions/connections/) opens details from a list row. Use the selection to explain credential actions.
- [Grafana Cloud Synthetic Monitoring](https://grafana.com/docs/grafana-cloud/observe-and-act/testing/synthetic-monitoring/create-checks/manage-secrets/) provides a central inventory of named secrets referenced by checks. Keep references visible where Wyrd supplies them.
- [GitHub Actions](https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/use-secrets) lets admins inspect repository access on organization secrets. Wyrd can show actual Gateway bindings. These represent usage, not an editable access policy.
- [Sentry’s organization token UI](https://github.com/getsentry/sentry/blob/master/static/app/views/settings/organizationAuthTokens/index.tsx#L160-L198) lists token metadata and gates revocation by permission. This is an adjacent credential workflow.

## Approved layout C

[C · Grouped inventory](c.png) is approved. It keeps all four sources together and uses the selected pane for deployment impact and allowed actions. The extra selection avoids repeating actions and leaves space for explanations. At narrow widths the pane replaces the list until closed.

[Partial access](partial.png) · [Dark mode](dark.png) · [Narrow view](narrow.png)

Offline samples only. Dialogs illustrate fields and close without accepting, transmitting or changing secret values. The examples fit one page per source. Production must keep independent pagination and distinguish access refusal, read failure and an empty result.

## KMS boundary

[WyrdKms](../../../../../../architecture/wyrd-security-posture.md#stored-secrets) encrypts each managed value with a fresh data key. The deployment wrapping key protects those data keys. Routine wrapping-key rotation rewraps the data keys while leaving the encrypted payload intact. This belongs to deployment operations. Renew encryption changes one data key. Replace changes the credential itself. Neither revokes a copied credential at the provider. Environment and external references remain managed at their sources. The [GitHub association](../../../../../../architecture/wyrd-security-posture.md#github-app-association) stores no tenant secret.
