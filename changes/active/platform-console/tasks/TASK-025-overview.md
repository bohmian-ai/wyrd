---
id: TASK-025
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-2, READ-3, AC-5, AC-6, AC-I]
depends_on: [TASK-019, TASK-020, TASK-018, TASK-023, TASK-026]
---

# Reconcile workspace health from authorized sources

Compose 019’s counts and invitations, 020’s providers, policy and expiration, 018’s GitHub state, 023’s deployments, controls and Gateway summary and 026’s Usage summary. Use their existing query options. Own Settings landing and integration links only.

**[Focused proof](README.md#focused-checks)** — Extend `server_platform/pg_principal_roles::console_overview_owner_costs` at composition and Board. Reuse eight measured source baselines. Measure actual depth, not the historical estimate.

## Acceptance

1. **ADM-2** — Open Settings with nonzero traffic, multiple ingress sources and standalone storage. Compare amounts and time windows with authorized sources. Show only supported attention links, keep Account deep links and refuse each summary independently.

2. **READ-3, AC-I** — Observe ten product requests in one wave, two parallel analytical statements and the eight individual metadata budgets plus at most four report reads. Count cold session and retries separately. No full reports, panel fan-out or per-row reads.
