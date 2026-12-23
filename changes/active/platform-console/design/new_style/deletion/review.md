# Workspace deletion and recovery

**Layout C approved.** [Interactive study](index.html) · [Source](study.js) · [Styles](study.css) · [Approved behavior](../usage/anniversary-billing.md#approved--voluntary-workspace-deletion)

A Northstar administrator needs to distinguish ending a subscription from closing a workspace. Keep Overview read-only. Put the review link at the bottom, away from everyday administration. The destination explains consequences before the administrator confirms. The workflow uses a 30-day recovery process.

## Walkthrough

1. Choose **Overview** in the study toolbar, then Review deletion → verify identity. Fresh company SSO illustrates one available method. No credentials are collected. The real server must bind proof to the authorized person, operation and tenant. Keep bootstrap credentials out of the browser. Platform access alone does not confer workspace administration. See [security posture](../../../../../../architecture/wyrd-security-posture.md#L207).
2. Review [hosted](c.png) or [self-hosted](oss.png) consequences. The alternate links use separate illustrative studies. The actual console should only show authorized [file downloads](../artifacts/review.md) and [usage CSV](../usage/review.md). There is no promise of a complete workspace archive. Only hosted plans offer subscription cancellation.
3. Type **Northstar** to enable scheduling. Recheck current human administrator permissions, fresh proof and immutable tenant identity on submit. If access changed, refuse. Clear protected data on shutdown. Notify admins and show the server-confirmed deadline. The example runs from Dec 18, 2026 at 14:00 UTC until Jan 17, 2027 at 14:00 UTC.
4. Choose **Recovery window** for [a later visit](pending.png). No normal workspace shell. Authorized administrators can confirm restoration before expiry. Recovery preserves remaining data. Normal expiration continues, paid renewals stay off and allowances do not reset. Enforce these rules independently of browser time.
5. Recovery ended and removal underway are separate states. At expiry serialize restoration against removal and check holds. Respect the approved accounting minimums, immutable backups and restore safeguards. No additional nonpayment waiting period. No claim of immediate physical deletion.

## Vendor evidence

- [GitHub](https://docs.github.com/en/organizations/managing-organization-settings/deleting-an-organization-account) requires an organization owner to type the name.
- [GitLab.com](https://docs.gitlab.com/user/group/) schedules group deletion for 30 days, stops scheduled jobs and permits restoration. Wyrd blocks normal workspace access immediately.
- [Google Cloud](https://docs.cloud.google.com/resource-manager/docs/delete-restore-projects) uses a 30-day recovery window and requires billing to be reconnected after restoration.
- [Sentry](https://docs.sentry.io/api/organizations/list-your-organizations/) exposes separate pending and in-progress organization deletion states. This is evidence for the state distinction only.

The existing [Overview](../workspace-overview/review.md) lacks this workflow. These are offline visual fixtures for the proposed capability. Scheduling, notifications and recovery have no external effects.
