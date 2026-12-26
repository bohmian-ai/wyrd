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
| 1 · Bounded directories | `wyrd-server-platform` `platform::routes::pg_tests` and `platform::identity::pg_tests` pin one statement of any kind per page at two sizes, leaving out only the commit of the permission decision. `wyrd-sql` plan tests cover 20,000 live rows, first and continued, searched and filtered, and name the exact indexes each plan reads, with no sort and no sequential scan. `platform directories page, filter and administer from one bounded read` counts one browser request per page and none on selection |
| 1 · Mail and providers | `an operator hands over, replaces, mails and resends a first administrator's invitation`, `a shared provider is offered only after its exact revision is tested and turned on` |
| 2 · Reservation and acceptance | `console::provisioning`: `an_invited_first_administrator_activates_a_reserved_workspace` (expiry, replacement, single activation, replay), `racing_reservations_and_acceptances_have_one_winner` (reservation, acceptance and revocation races, suspended issuer, interrupted headless creation), `a_first_administrators_link_is_mailed_or_handed_over` |
| 3 · Atomic administrators, refused powers | `console::provisioning::administrators_register_atomically_and_never_gain_emergency_powers`, `console::a_registered_operator_signs_in_with_a_platform_password` (cross-plane cookies, headless-only creation) |
| VIS-1 | `platform pages fit the approved studies in both themes and at every width`, with captures at 1440, 1280 and 390 pixels compared by eye with `platform-auth`, `platform-directory`, `platform-overview` and `platform-config` |

### Review closure

The independent review of `ea06ad4b71c2d6f4911ddbe6e4cd439670e02c88` returned
`FIX_REQUIRED`. The fixes are in `80d711b123d7ae1cd3cebe44a241eaff81b3d4b3`.

| Finding | Fix | Proof |
| --- | --- | --- |
| F-01 · Original method not enforced | `PlatformBrowserSession::require_method` in `wyrd-auth` guards password proof, the start of an IdP re-authentication and its finish | `console::a_session_is_confirmed_only_through_the_method_that_created_it`: one administrator holding both methods, both mismatches refused over HTTP, stale proof and the refused change unchanged |
| F-02 · Cancelled SSO still refreshes | `DELETE /platform/browser/oidc/reauth` deletes the session's pending login. The dialog closes only after the server has withdrawn it, and offers Cancel again if that fails | `console::a_cancelled_confirmation_never_refreshes_its_session` (return after cancelling, and one the provider was still answering). The SSO browser case saves again after the late return without resetting proof and is asked to confirm |
| F-03 · Ownership established too late | Every claim records `creation_attempt_id` and returns a `TenantClaim`. Tenant initialization holds it, and reserve, promote and fail all require it | `console::provisioning::a_superseded_creation_attempt_changes_nothing_when_it_resumes`: stalled, reclaimed and resumed attempts for reservation over reservation, headless over reservation and reservation over headless |
| F-04 · Incomplete teardown | `PlatformLayout` hides the console and discards its cache on expiry, sign-out, another window's change and page restoration, then reads the session again. Every sensitive action, including mail and provider tests, goes through the confirmation boundary, where a `401` ends the session and refused proof does not | `a platform session that ended hides the console, whatever finds out`: an expired save and an expired confirmation. `Back restores a live platform console and never one whose session ended elsewhere`: real back/forward-cache restores in full Chromium |
| F-05 · Statement evidence too narrow | `StatementLog::product` counts every statement. `plan_nodes` and `plan_indexes` in `wyrd-dev-fixtures` replace five plan parsers | The directory statement tests and four plan tests named above, with exact index lists |
| F-06 · Cache and retry policy bypassed | Settings reads use `CACHE_TIERS.settings` and live counts `CACHE_TIERS.progress`. Confirmed changes invalidate the overview. `ReadProblem` is the manual retry. The server's provider-test page signals completion, which replaces the focus listener | `a platform read that keeps failing offers a retry`, no repeated read on a fresh revisit in the navigation case, and the provider case with no synthetic focus |

The second review, of `c841723473d4d31e0e2868f024fd86643957864c`, closed every
finding but one case of F-04, fixed in `f412fa7e6a12c7cb82e4d2783a1baf479c09f6da`:

| Finding | Fix | Proof |
| --- | --- | --- |
| F-04 · Expired SSO confirmation kept the console | After any refused SSO return, `confirm.tsx` reads the session again, as refused passwords already did. A live session keeps the draft and names the expected person. An ended one clears the console and returns to sign-in | `a platform SSO administrator confirms only as themselves and only while the change is pending`: the wrong person keeps the draft, and a session that expires while the provider is answering leaves for sign-in with the change never sent |

The Rust journeys for F-01 to F-03 and the expired SSO case were each seen to
fail with their fix removed.

Only full Chromium keeps pages for Back, so `test:identity:ui` installs it
beside the headless shell the other cases use.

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
