# Platform configuration

**Layout C approved for sign-in providers and mail.** The [approved security revision](#approved-security-revision) defines the credential boundary.

Keep the [approved shell](../platform-overview/review.md) and two independent destinations. Each page loads only its own data. Operators can see what is saved, perform a test or review the outcome without entering edit mode.

## Existing Wyrd behavior to preserve

- [Sign-in providers](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/platform-providers.tsx) reads Google and GitHub together. [Set up](setup.png) with the callback URL and guidance from Rust. [Replacement](replace.png) immediately takes the shared client offline. Warn before saving. Test the exact revision through a real sign-in, re-read the server state, then [enable explicitly](tested.png). A closed popup, failed test or newer revision must never count as success. Enabled remains subject to workspace policy. Keep company SSO and platform operator sign-in separate.
- [Mail](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/platform-mail.tsx) reads one saved relay. [Replacement](mailEdit.png) retains a blank password for the same username. A changed username needs its password. Explicit removal clears both. Test the saved relay only. Show acceptance or refusal without promising inbox delivery. No configured relay means setup and no test action.

Use existing [platform session and proof rules](../../../../../../architecture/wyrd-security-posture.md#platform-console-browser-sessions). Verify stale revisions, provider activation, retained and removed credentials, SMTP rejection and partial maintenance during implementation. No new configuration endpoints proposed. These fixtures simulate actions with read-only secret fields and sample responses. No provider, SMTP or KMS calls.

## Comparable products

- [Grafana](https://grafana.com/docs/grafana/latest/setup-grafana/configure-access/configure-authentication/google/) exposes the Google client in Administration → Authentication. Its [envelope encryption documentation](https://grafana.com/docs/grafana/latest/setup-grafana/configure-security/configure-database-encryption/) distinguishes data keys from their wrapping key.
- [Sentry](https://github.com/getsentry/sentry/blob/master/static/app/views/admin/adminMail.tsx) places test send alongside the mail configuration with result feedback.
- [GitLab](https://docs.gitlab.com/administration/settings/sign_in_restrictions/) separates sign-in policy from [SMTP verification](https://docs.gitlab.com/tutorials/install_gitlab_single_node/), which its self-managed guide performs via the Rails console.
- [OpenObserve](https://openobserve.ai/docs/administration/configuration/environment-variables/) documents deployment SMTP settings as environment variables. This supports the deployment scope only.

The layout recommendation is a Wyrd design decision. The evidence supports separate responsibilities and testable configuration. It does not establish one universal layout.

## Scope clarification

Layout C does not transfer workspace credential ownership to platform administrators. [Workspace Secrets](../secrets/review.md) retains owner-authorized credential changes. [Wyrd’s stored-secret model](../../../../../../architecture/wyrd-security-posture.md#stored-secrets) uses a deployment wrapping key and independent scope-bound data keys. Platform maintenance covers both scopes and returns counts plus limited failure metadata. It provides no plaintext read or workspace credential editor. Workspace-supplied wrapping keys and independent tenant key revocation are outside the current contract. This page makes no claim about encryption of Bifrost data or artifacts.

## Approved security revision

Keep C for providers and mail. Remove Stored secrets from platform navigation and remove its browser mutation. Keep the existing HTTP/CLI operator workflow under the [approved stored-secret spec, REQ-010](../../../../../inactive/stored-secret-encryption/spec.md#deployment-wrapping-key-lifecycle). Workspace Settings → Secrets remains the place to manage resource credentials.

Reuse [WyrdKms](../../../../../../architecture/wyrd-security-posture.md#stored-secrets). Keep a fresh authenticated data key per value, scoped to its tenant or platform owner, under the configured deployment wrapping key. Use an external KMS for hosted deployments and retain the existing self-hosted options. No intermediate tenant keys, workspace KMS setup, generic decrypt action or customer key revocation promise. Bifrost, object storage and backups have separate coverage. A compromised service identity with sufficient key access and ciphertext can expose multiple tenants.

Enforce the distinction in Rust. Deny browser callers for deployment key maintenance and tenant administrator credential recovery. Remove recovery from the ordinary human platform grant. Keep the existing separately held emergency platform credential for authorized headless recovery. Do not allow ordinary administrators to issue equivalent credentials or grant themselves those powers. Preserve owner-specific workspace actions, platform SMTP and shared provider configuration. Review [default grants](../../../../../../crates/wyrd/wyrd-server/src/boot/init.rs#L67-L78), [human registration](../../../../../../crates/wyrd/wyrd-server/src/components/platform/identity.rs#L678-L691), already persisted grants and [maintenance authorization](../../../../../../crates/wyrd/wyrd-server/src/components/platform/stored_secrets.rs#L416) together. No new role hierarchy. Require denied browser and ordinary grant paths, allowed authorized operator paths, rejection of cross-workspace envelope substitution, and unchanged credential behavior after rewrap. Preserve redacted permission records. No production changes in this study.

Evidence: [Langfuse Cloud](https://langfuse.com/security/security-faq) and [self-hosting](https://langfuse.com/self-hosting/configuration/encryption) distinguish managed encryption from installation configuration. [OpenObserve provider credentials](https://github.com/openobserve/openobserve/blob/daa24b220895a4325bc1e1192ed36a650cba213c/src/infra/src/table/providers.rs#L16-L20) use a [system-generated organization data key](https://github.com/openobserve/openobserve/blob/daa24b220895a4325bc1e1192ed36a650cba213c/src/infra/src/table/cipher.rs#L374-L384). [Databricks on AWS](https://docs.databricks.com/aws/en/security/keys/configure-customer-managed-keys) offers account-admin-managed cloud key references assigned to workspaces. These are different choices of key custody. The approved console boundary applies least privilege to Wyrd's existing surfaces, consistent with [AWS separation of key administration and key use](https://docs.aws.amazon.com/kms/latest/developerguide/key-policy-default.html).
