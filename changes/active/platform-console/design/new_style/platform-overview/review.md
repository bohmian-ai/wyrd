# Platform navigation and overview

**C approved.** [Interactive mock](index.html) · [Source](study.js) · [Styles](study.css)

## Wyrd today

The [platform layout](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/platform-layout.tsx) already separates six destinations after the [security revision](../platform-config/review.md#approved-security-revision) from workspace navigation. A trace belongs under Performance. Retain the platform identity, theme and sign-out controls. Keep the [platform session and fresh proof](../../../../../../architecture/wyrd-security-posture.md#platform-console-browser-sessions) separate from workspace access. No workspace switcher or product rail.

The [overview](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/platform-overview.tsx) reads one [server projection](../../../../../../crates/wyrd/wyrd-server/src/components/platform/social.rs#L159-L190). Active workspace count, enabled and total providers, mail relay configuration and login settings suffice. Link the three summary values to their existing pages. Avoid extra reads, live health claims, cross-workspace evidence and billing totals.

## Approved layout

- [C · Grouped sidebar](c.png) keeps Overview first, groups Workspaces and Admins under Administration, places Sign-in providers and Mail under Configuration and keeps Performance under Operations. Operators can check deployed settings before opening [Edit settings](challenge.png). Costs one click per edit.

[GitLab](https://docs.gitlab.com/administration/admin_area/) gives administrators a separate instance dashboard. [Grafana](https://grafana.com/docs/grafana/latest/administration/roles-and-permissions/) distinguishes server administration from organization administration. [Sentry](https://github.com/getsentry/sentry/blob/master/static/app/views/admin/adminLayout.tsx) reuses Settings layout and breadcrumbs for its admin area. [OpenObserve](https://openobserve.ai/docs/user-guide/account-administration/identity-and-access-management/role-based-access-control/) distinguishes root authority from organization roles. The latter is authority evidence only. Wyrd's platform identity does not grant workspace data access. Grouping and the editor placement are Wyrd proposals.

## Review states

[Dark](dark.png) · [Narrow](narrow.png)

Derive the two self-service paths from saved configuration. Email requires sign-up, passwords and a configured mail relay. Provider sign-up requires sign-up and an enabled provider. Show configuration only. No reachability probes. The cap includes failed sign-ups and excludes admin provisioning. Keep Turnstile secrets write-only. A blank replacement keeps the stored secret. On save the server checks recent proof for the same operator, using the current platform login method. The sample illustrates stale proof and SSO. Recheck the overview after successful changes.

The study simulates navigation boundaries, sign-in and edits using local fixtures. Enter no real credentials. Other destinations remain separate reviews. Verify permission separation, configuration combinations, failed saves, proof expiry and secret redaction during implementation.
