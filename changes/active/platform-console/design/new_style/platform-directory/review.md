# Platform workspaces and admins

**C approved for both directories.** [Interactive mock](index.html) · [Admin comparison](index.html?admins) · [Source](study.js) · [Styles](study.css)

## Current Wyrd

[Workspaces](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/platform-workspaces.tsx) and [Admins](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/platform-admins.tsx) each read a newest-first cursor page of 100. The former handles suspend and resume. The latter includes root-key metadata, SSO linkage, password setup and status changes. The browser currently registers a password admin and sets the password in separate requests. [Registration](../../../../../../crates/wyrd/wyrd-server/src/components/platform/identity.rs#L663-L692) writes the principal and platform grant together despite an older comment. SSO registration already accepts a matching claim. [Workspace provisioning](../../../../../../crates/wyrd-spec/src/auth/tenant_admin.rs) returns a one-time machine credential. Preserve headless creation and recovery.

## Layouts

Open the directory with no selection. Preserve selection, filters, list position and cursor on return. On [narrow screens](narrow.png) replace the list with the selection. The [dark example](dark.png) uses the same shell. Use the existing row fields in the inspector. [Resources C](../quota/review.md) opens only on demand for the selected workspace. Keep its content inside the approved platform shell. The older quota study's sidebar is illustrative. No workspace impersonation or row-by-row usage reads.

## Four references

- [GitLab](https://docs.gitlab.com/user/profile/account/create_accounts/) lets admins create users from the Admin area. Recipients set a password through the emailed link. [Moderation](https://docs.gitlab.com/administration/moderate_users/) separates access changes from account deletion.
- [Grafana](https://grafana.com/docs/grafana/latest/administration/organization-management/) supports organization creation in the browser. Its creator becomes an organization administrator. Wyrd should keep platform and workspace authority separate. [Server user management](https://grafana.com/docs/grafana/latest/administration/user-management/server-user-management/) opens a selected account for changes.
- [Sentry](https://github.com/getsentry/sentry/blob/master/static/app/views/admin/adminOrganizations.tsx) uses search and cursor pagination for organizations. Its [member invitations](https://docs.sentry.io/api/organizations/add-a-member-to-an-organization/) are organization scoped.
- [OpenObserve](https://openobserve.ai/docs/user-guide/account-administration/identity-and-access-management/organizations/) supports UI organization creation with permission controls. Its [local user contract](https://openobserve.ai/docs/reference/api/user/create/) accepts a password and role in a single operation.

## Proposed additions for specification

- Create workspace collects name, key and first administrator email. Reuse Wyrd's [owner initialization and invitation rules](../../../../../../architecture/wyrd-security-posture.md#L465-L487). Reserve the key for a pending setup and activate only after the first admin completes enrollment. Never expose a bootstrap credential or auto-enroll the platform operator. Treat this as a new first-owner invitation contract, separate from invitations authorized by an existing workspace admin. Bind acceptance to that creation attempt. Retrying cannot create duplicates. Revalidate authority and support expiry, revocation and replacement. Show relay acceptance, delivery failure with resend or secure manual handoff when mail is off. A link does not prove contact ownership.
- Add admin uses pre-registration with a claim when platform OIDC is configured. Show local setup for password deployments. One server operation must validate and commit the local password, identity and grant together or create nothing. Keep [password replacement](index.html?admins&state=reset) independent. Never show a stored secret.
- Search over the entire directory and filter by status before pagination. This needs new server query parameters. Keep one bounded request per page, reset the cursor on filter changes and avoid any extra read to open a visible row.

Keep current [security boundaries](../../../../../../architecture/wyrd-security-posture.md#platform-console-browser-sessions). Require fresh proof for sensitive changes. Verify suspend, resume, protected system workspace, no changes to failed or provisioning workspaces, current admin, root metadata and server refusal to remove the final access path. Verify invitation replay, first-owner isolation and all-or-nothing password registration.

Offline study only. Search operates on sample rows. Password fields are inert. No accounts, credentials, invitations or actual access changes are generated.
