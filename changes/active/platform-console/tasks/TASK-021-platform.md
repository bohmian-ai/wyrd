---
id: TASK-021
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-3, RT-6, STORE-1, AC-5]
depends_on: [TASK-004]
---

# Sign in as an operator and provision a workspace

Use the separate platform session, `TenantProvisioning` and existing platform identity and recovery owners. Provide authenticated directories and operator entry to 022, 027 and 032. Workspace access never follows from platform identity.

**[Focused proof](README.md#focused-checks)** — Focus `server_platform/platform_admin_e2e` console, setup, methods and signup plus Identity. Retain replica session termination. Exercise sensitive operations through the real confirmation boundary.

## Acceptance

1. **ADM-3** — Enter through registered methods, navigate bounded directories and configure mail and providers. Check idle, absolute and same-method fresh proof limits. Wrong identity, cancellation, blocked popup and late callback preserve drafts without resuming a different action.

2. **ADM-3, STORE-1** — Race workspace reservation and owner acceptance. Exercise expiry, revocation, replacement, mail failure and manual handoff. Activate once on acceptance. Reject duplicate creation and respect suspension and protected workspaces.

3. **ADM-3** — Prove atomic local admin creation or rollback and preregistered OIDC access. Refuse cross-plane credentials, browser recovery and self-escalation. Preserve separately authorized headless operations.

## Evidence

Results are for the commit that adds this section. The commands and their
outcomes are reported with it.

| Criterion | Proof |
| --- | --- |
| 1 · Entry, session limits, confirmation | `platform_admin_e2e::console` (existing methods, idle, absolute, replica and fresh proof journeys). `tests/platform.integration.test.ts`: `a platform operator signs in to the console and navigates it by route data`, `a password administrator confirms the pending change or keeps the draft`, `a platform SSO administrator confirms only as themselves and only while the change is pending` (wrong identity, blocked popup, late callback after cancel) |
| 1 · Bounded directories | `wyrd-server-platform` `platform::routes::pg_tests` and `platform::identity::pg_tests` pin one metadata statement per page at two sizes. `wyrd-sql` plan tests cover 20,000 live rows, first and continued, searched and filtered: index order, no sort, no sequential scan. `platform directories page, filter and administer from one bounded read` counts one browser request per page and none on selection |
| 1 · Mail and providers | `an operator hands over, replaces, mails and resends a first administrator's invitation`, `a shared provider is offered only after its exact revision is tested and turned on` |
| 2 · Reservation and acceptance | `console::provisioning`: `an_invited_first_administrator_activates_a_reserved_workspace` (expiry, replacement, single activation, replay), `racing_reservations_and_acceptances_have_one_winner` (reservation, acceptance and revocation races, suspended issuer, interrupted headless creation), `a_first_administrators_link_is_mailed_or_handed_over` |
| 3 · Atomic administrators, refused powers | `console::provisioning::administrators_register_atomically_and_never_gain_emergency_powers`, `console::a_registered_operator_signs_in_with_a_platform_password` (cross-plane cookies, headless-only creation) |
| VIS-1 | `platform pages fit the approved studies in both themes and at every width`, with captures at 1440, 1280 and 390 pixels compared by eye with `platform-auth`, `platform-directory`, `platform-overview` and `platform-config` |

Decisions a reviewer should know:

- Migration `20261205100000_first_owner_invitations.sql` is the STORE-1
  "Identity and lifecycle" change. It extends the existing invitation table
  instead of adding one.
- `POST /platform/tenants` answers with a tenant bootstrap credential, so
  ADM-3 leaves it to the headless platform credential. The browser reserves a
  workspace through `POST /platform/tenants/reservations`.
- The Performance page and the workspace Resources entry shown in the studies
  belong to 022 and 027 and are not linked yet.
- A search that matches almost nothing walks the whole live directory index.
  A trigram index would need its own STORE-1 decision.
