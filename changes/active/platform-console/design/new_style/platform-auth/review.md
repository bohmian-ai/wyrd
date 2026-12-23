# Platform sign-in and reauthentication

**C approved.** [Sign in](index.html) · [Confirm a change](index.html?s=sso) · [Password confirmation](index.html?s=password)

[Sign-in](login.png) · [Password only](local.png) · [SSO only](oidc.png) · [Expired session](ended.png) · [Confirm with SSO](c.png) · [Confirm with password](password.png) · [Overview](full.png) · [Dark](dark.png) · [Blocked pop-up](blocked.png) · [Different admin](mismatch.png) · [Waiting for SSO](waiting.png)

## Journey

Use the workspace sign-in composition with explicit deployment context. Offer only the methods Rust returns. Keep workspace registration, invitations, workspace recovery and API keys off this page. A platform session expires after 15 minutes idle or eight hours total. Follow the [platform session authority](../../../../../../architecture/wyrd-security-posture.md#platform-console-browser-sessions).

When Rust requires confirmation, identify the current administrator and describe the pending action and its scope. Use that administrator’s original method. Keep the draft on cancellation, refusal, a blocked window or another identity returning. Resume only the still-pending action after successful proof. Ignore a late callback after cancellation. Rust rechecks permissions and the five-minute freshness window. An expired session returns to platform sign-in.

The [Overview dialog](../platform-overview/study.js) demonstrates a deployment-wide workspace limit change. The offline preview jumps from sign-in to a later save that requires confirmation. Choose **Simulate SSO success** while waiting to complete it. Credentials are illustrative. The preview makes no authentication requests.

## References

[GitLab Admin Mode](https://docs.gitlab.com/administration/settings/sign_in_restrictions/#admin-mode) and [Sentry superuser checks](https://github.com/getsentry/sentry/blob/master/src/sentry/api/exceptions.py) illustrate additional authentication for privileged operations. [Grafana](https://grafana.com/docs/grafana/latest/setup-grafana/configure-access/configure-authentication/grafana/) supports configured sign-in methods. [OpenObserve](https://openobserve.ai/docs/user-guide/account-administration/identity-and-access-management/role-based-access-control/) distinguishes root authority from organization permissions.
