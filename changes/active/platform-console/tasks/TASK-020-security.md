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

Base `576cc7bd400311849399010beb42a27482bddd1a`. No migration and no API route was added. The server already owned staging, testing, activation, policy, replacement, renewal, revocation and expiration.

| Item | Proof |
| --- | --- |
| 1 | `production required company SSO settings`: unlinked count before and inside the confirmation, recent-proof refusal with a company sign-in link, password session ended and password login refused on both replicas, no outage alternative offered. CLI renewal and social sessions: `platform_admin_e2e::company_sso`. |
| 2 | `production provider replacement settings`, `OIDC-off credential UI` and `production SSO crosses replicas` drive stage, discard, test, activate, cancel and remove through the page. `Secrets adds, replaces, renews and revokes a provider key without ever showing its value` checks every `/v1` reply, browser storage, the URL and the document for both submitted values. |
| 3 | `Data expiration sets and clears one table rule with one request each and rereads nothing` covers the request budget, the workspace default, a read-only role and a refused viewer. Bounds: `spa/lib/expiration.test.ts`. The Secrets case pins four owner reads and no session enumeration. |
| Reads for 025 | `humanConnectionsQueryOptions`, `loginPolicyQueryOptions`, `tableExpirationsQueryOptions` and `defaultRetentionQueryOptions` in `spa/lib/queries.ts`. |
| VIS-1 | `Settings security studies hold at 1280, 1440, and 390 in both themes`, plus the active, confirm and required sign-in states in the required-SSO case, compared with `design/new_style/{sign-in,secrets,expiration}`. |

A cold Sign-in load costs three parallel reads, Secrets four and Data expiration two, plus the shared profile read. None grows with rows.

### Deferred links

- Sign-in omits the study's "Review people" link until People ships in 019.
- Secrets names Gateway deployments as text until their page ships in 023.
- Integrations belongs to 018, so the Settings sidebar omits it.
