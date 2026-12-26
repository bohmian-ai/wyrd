---
id: TASK-020
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-2, RT-6, RT-4, AC-5]
depends_on: [TASK-004]
---

# Enforce company sign-in and replace workspace credentials

Extend existing workspace identity, provider and secret controls from 002–003B. Keep replacement with each resource owner. Supply provider state, login policy and expiration reads to 025. Platform recovery stays in 021.

**[Focused proof](README.md#focused-checks)** — Focus `server_platform/platform_admin_e2e` company SSO, contacts and stored secrets. Use Identity for replica, replacement and enrollment behavior and Board for affected Settings reads.

## Acceptance

1. **ADM-2, RT-6** — Show unlinked users before enforcing SSO. Require recent company proof and terminate affected password and social sessions and renewals across replicas. A blocked provider offers no bypass.

2. **ADM-2** — Stage, discard, test and activate the exact replacement. Check local administration with OIDC off, provider removal and cancellation, denied or foreign administrators and unchanged headless access. Never return existing secret values.

3. **ADM-2, RT-4** — Respect owner-specific integration settings and retention minimums. Account omits admin totals. Credential paging skips discovery. Set and clear expiration without reloading access counts.

## Execution evidence

Base `576cc7bd400311849399010beb42a27482bddd1a`. First candidate `01ffd1506784f232e898b24abeddeab131af7b22`; review findings F-01 to F-05 closed in `fd58f47787c40b1dd1ee330a731374778593e474`, and the F-03 follow-ups in `449960ad1cbe4db242794af6f6c4494c96121f32` and `da71a6255a33dc3a65ca2c96ad23445a2586e633`. No migration and no API route was added. The server already owned staging, testing, activation, policy, replacement, renewal, revocation and expiration.

| Item | Proof |
| --- | --- |
| 1 | `production required company SSO settings`: unlinked count before and inside the confirmation, recent-proof refusal of a password session and of a bearer-key policy `PUT`, company sign-in through the refusal's link and enforcement after a renewed confirmation, password session ended and password login refused on both replicas, no outage alternative offered. CLI renewal and social sessions: `platform_admin_e2e::company_sso`. |
| 2 | `production provider replacement settings`, `OIDC-off credential UI` and `production SSO crosses replicas` drive stage, discard, test, activate, cancel and remove through the page. `Secrets adds, replaces, renews and revokes a provider key without ever showing its value` checks every `/v1` and `/auth` reply, browser storage, the URL and the document for both submitted values. `Each owner replaces or renews its own stored secret and keeps its settings` does the same for all four owners and checks the stored values. |
| 3 | `Data expiration sets and clears one table rule with one request each and rereads nothing` covers the request budget, the workspace default, a read-only role and a refused viewer. Bounds: `spa/lib/expiration.test.ts`. The Secrets case pins four owner reads and no session enumeration. |
| Reads for 025 | `humanConnectionsQueryOptions`, `loginPolicyQueryOptions`, `tableExpirationsQueryOptions` and `defaultRetentionQueryOptions` in `spa/lib/queries.ts`. |
| VIS-1 | `Settings security studies hold at 1280, 1440, and 390 in both themes`, plus the active, confirm and required sign-in states in the required-SSO case, compared with `design/new_style/{sign-in,secrets,expiration}`. |

A cold Sign-in load costs three parallel reads, Secrets four and Data expiration two, plus the shared profile read. None grows with rows.

### Review findings closed

| Finding | Correction | Proof |
| --- | --- | --- |
| F-01 | The recent-login link carries `next` for Settings Sign-in. The provider callback always returns to workspace Home, so the pending-login marker holds `next` and `TenantLayout` continues there after `safeNextPath` validates it again. | `production required company SSO settings` follows the link in Chromium, completes Keycloak sign-in, lands on Settings Sign-in with the policy unchanged, confirms again and enforces. |
| F-02 | `changeStep` in `spa/lib/sign-in.ts` alone decides what changes a connection. The active one offers no replacement while another is staged; the staged one offers "Continue in Sign-in". | `Each owner replaces or renews its own stored secret and keeps its settings`: both rows with distinct issuers and client IDs, then the active row again after the candidate is discarded. |
| F-03 | Sign-in, Data expiration and the off-page key lookup show each read's result or failure on its own, with a Retry of that read (`ReadFailed`). Without the policy, deactivation and removal are held back. | `Settings security reads fail, retry and recover one at a time`: six reads fail by a cut connection. Each sends three requests, and Retry sends exactly one, for that read. |
| F-03 follow-up | `currentData` in `spa/lib/query.ts` treats a failed reread as unknown although the cache keeps the earlier answer. Sign-in, Secrets and Data expiration act only through it, and open confirmations close with the answer they relied on. Deactivate, Remove and Discard also wait while a reread is running. | `A failed policy reread holds back ending company sign-in until it recovers`: another administrator requires SSO, the stale change gets `409`, the reread fails, and Deactivate and Remove are disabled. Retry sends one policy read and restores the requirement and the removal warning. The Gateway key case checks the same for Secrets. |
| F-03 cached lookup | Secrets uses the by-name key lookup only while the listed page was read and lacks that key, so a disabled lookup's cached answer selects nothing. A pending confirmation closes with its secret. The expiration default dialog also needs the write permission its button needs. | `Secrets adds, replaces, renews and revokes a provider key without ever showing its value` looks a key up by name, returns to the first page, renews it and fails the reread with the Revoke confirmation open: the confirmation, inspector and row all go, and Retry restores the key without reopening the confirmation. Using the cached lookup again makes the case fail. |
| F-04 | A workspace is seeded through the real owner routes with two Gateway keys, four notification connections, two trusted issuers and an active and a staged confidential company connection. Replies are read in full before the page receives them, and an unread reply fails the case. | The same case drives each owner's replace or renew. `SecretsWorkspace::verify` then opens every stored value through its owner: replacements hold the submitted value, renewals hold the old value in a new envelope, and settings are unchanged. A viewer is refused by all four owners. Sending a wrong header name from the page makes the check fail. |
| F-05 | Tests use the generated `HumanConnectionView`, `HumanConnectionsResponse`, `LoginPolicyChange` and `LoginPolicyView`. | `production provider replacement settings` compares the tested candidate's id and revision with the activated connection. `production required company SSO settings` sends the bearer policy `PUT` and expects `WYRD_AUTH_403_RECENT_LOGIN_REQUIRED`. |

The confidential Keycloak test client now also accepts loopback redirect URIs, as the public one already did.

### Deferred links

- Sign-in omits the study's "Review people" link until People ships in 019.
- Secrets names Gateway deployments as text until their page ships in 023.
- Integrations belongs to 018, so the Settings sidebar omits it.
