---
id: TASK-027
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-2, ADM-3, STORE-1, AC-6]
depends_on: [TASK-026, TASK-021]
---

# Change an operator quota without resetting usage

Combine 021’s operator session with 026’s measured usage in existing tenant policy routes, cache and ingress budget owner. Supply effective limits and expected revision to 029. No hosted authority required.

**[Focused proof](README.md#focused-checks)** — Focus `server_platform/platform_admin_e2e::tenant_policy` and the Resources browser view. Reuse fixed-statement and tighter-limit cases. Exercise actual admission.

## Acceptance

1. **BILL-2, ADM-3** — Read both allowances, current consumption, freshness and limiting source. Raise the Free operator limit from 5 to 8 GiB. Preserve counters and unrelated overrides. Deny tenant self-elevation. Race edits, reread and reconfirm on stale revision.

2. **BILL-2** — Submit with a tighter workspace rule and again when the operator override is effective. Observe the appropriate refusal and admission without repricing history or charging Free overshoot. Preserve override provenance for plan changes.
