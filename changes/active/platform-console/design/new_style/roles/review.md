# Roles and permission selection · revised December 18

**C · Grouped permissions and grant preview approved.** [Interactive mock](index.html) · [Role directory](list.png) · [Grant preview](grant.html) · [Notification permissions](notifications.png) · [Dark](dark.png) · [Narrow](narrow.png)

## Current Wyrd behavior

The [Roles page](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-roles.tsx) searches by name prefix, lists 50 roles per page, expands operations inline, links member counts to People and edits a custom role by name. Built-ins are read-only. An existing role cannot be renamed or deleted while assigned. Keep the affected-account warning. The [grant form](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/settings/GrantFields.tsx) sets one explicit scope per assignment. The [Rust compiler](../../../../../../crates/wyrd-spec/src/auth/access.rs#L366) skips incompatible operations and rejects an empty grant.

The [current browser choices](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/access.ts) and the compiler’s implicit execution read predate the [approved design changes](../../notes.md). These mocks illustrate the new design. The proposed permission catalog is represented by a sample subset, including independent Card and execution reads. The planned catalog must determine eligibility and supported scope kinds. It must distinguish permissions available for custom roles from built-in definitions. The example descriptions and categories are presentation proposals.

## Vendor UI evidence

- [Datadog](https://docs.datadoghq.com/account_management/rbac/) starts edits in the role directory and shows permission choices in its role editor. Keep the directory as the entry point.
- [GitHub](https://docs.github.com/en/enterprise-cloud%40latest/organizations/managing-peoples-access-to-your-organization-with-roles/managing-custom-organization-roles) separates organization and repository permissions when adding permissions. B uses Wyrd categories for the same navigation purpose.
- [Grafana](https://grafana.com/docs/grafana/latest/administration/roles-and-permissions/access-control/assign-rbac-roles/) documents a role picker on users and teams. This is assignment evidence only.
- [Sentry’s member form](https://github.com/getsentry/sentry/blob/master/static/app/views/settings/organizationMembers/inviteMember/orgRoleSelect.tsx#L53-L72) pairs role names with descriptions. Apply that pattern to permission choices. The four products do not establish a single standard editor layout.

## Edit a custom role

Approved layout C. Search for Notifications. The four original selections remain visible while six destination and connection permissions appear. Removing Card read leaves execution read selected. Keep audit history separate from Card kinds. No Trigger, Operator or Audit Card picker appears. New role, editing and deletion remain dialogs. See create, [built-in detail](builtin.png) and blocked deletion.

## Assignment in People

The [companion preview](grant.html) illustrates the original four choices on the sample role independently of unsaved editor changes. The existing Add role flow handles one subject, one role and one explicit scope. It previews only this assignment's contribution. Other grants and credential restrictions still apply.

| Example | Applicable permissions |
|---|---|
| Agent family | Card and execution reads |
| Verifier family | Both reads and Verifier run |
| Gateway deployment | Gateway invoke only |
| Notification destination | None, so disable Add role |

The preview explains exclusions and family coverage. Use the loaded catalog and role without a preview request. Keep Rust validation authoritative. No bulk grant workflow. Reuse the existing paged role picker and typed scope controls in production. The offline samples use fixed example targets. No real authorization state changes.

[Editor source](study.js) · [Styles](study.css) · [Illustrative catalog](fixtures.js) · [Preview source](grant.js) · [Preview styles](grant.css)
