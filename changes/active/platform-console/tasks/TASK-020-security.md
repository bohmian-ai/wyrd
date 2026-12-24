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
