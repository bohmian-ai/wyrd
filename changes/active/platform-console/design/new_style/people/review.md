# People management

[Interactive mock](index.html) · [Directory](list.png) · [Pending invitations](pending.png) · [Suspended](suspended.png) · [Dark](dark.png) · [Narrow](narrow.png) · [Styles](study.css) · [Interaction](study.js)

**C · Compact approved.** Select Cam Morgan. Their viewer role comes from company sign-in, their reviewer grant applies to one Repository family, and their analyst grant comes through a group. Only the direct reviewer grant offers Remove. Open the delivery warning to find the failed invitation. Try Invite people and switch between Members and Invitations.

Approved layout C. Start with the directory unless a person is selected in the URL. Selection opens one right pane. Clearing it restores the full directory. Preserve the list position, filters and selected person on return. Show the selected person alone on narrow screens with a close control. Use dialogs for invitations, role assignment and confirmations.

## Comparison

- [GitHub](https://docs.github.com/en/enterprise-cloud%40latest/organizations/managing-membership-in-your-organization/canceling-or-editing-an-invitation-to-join-your-organization) separates pending invitations in People. Wyrd supports resend and revoke.
- [Datadog](https://docs.datadoghq.com/account_management/users/) presents users, roles and invitation status together. Keep a failed delivery visible from Members.
- [Grafana](https://grafana.com/docs/grafana/latest/administration/user-management/manage-org-users/) documents both organization role assignment and identity-provider synchronization. Show who controls each grant.
- [Sentry](https://docs.sentry.io/api/organizations/add-a-member-to-an-organization/) associates roles with invitations and distinguishes pending members. This is contract evidence. Wyrd uses its own scoped grants.

## Handoff

Follow [People selection](../../../spec.md#administration), the [directory](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-people.tsx), [account detail](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/components/settings/AccountDrawer.tsx), [selected reads](../../../../../../crates/wyrd/wyrd-server/wyrd-ui/app/server/access.ts#L75) and [invitation lifecycle](../../../../../../architecture/wyrd-security-posture.md#L465).

Reuse directory counts, name or email search, role filter and pending invitations. Keep directory pages of 100, grants of 50 and bounded credential metadata. Read selected access and credentials only when selected. No row-by-row reads. Omit keys when their read is denied. Preserve direct, group and provider provenance, explicit scope and server authorization. People supports key revocation only. Suspending requires a reason, ends sessions and key access, cancels unfinished Verifier executions and keeps roles. No resume control or Audit destination.

For bulk invites preserve independent recipient outcomes and one-time links. Resending replaces the link. Emailed indicates relay acceptance. Show failed and not emailed states distinctly. This offline study uses sample roles, example scopes and simulated successful submissions. No messages, live links or account changes. Reuse the full existing scope and role pickers, pagination and refusal states in the rebuild.
