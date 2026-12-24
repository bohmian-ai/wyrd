---
id: TASK-030
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-2, BILL-3, BILL-4, STORE-1, AC-6]
depends_on: [TASK-029, TASK-028]
---

# Change plans and reconcile a billing cycle

Use 029’s transition, 028’s cleanup and 026–027’s usage and effective policy. Keep one charge calculation for quotes, cycle reconciliation and operator views. Browser return reads server state only.

**[Focused proof](README.md#focused-checks)** — Use focused arithmetic checks against [independent amounts](../design/new_style/usage/pricing-cases.csv), then affected policy and Identity usage cases. Follow the [billing matrix](../design/new_style/usage/delivery-plan.md#acceptance-matrix).

## Acceptance

1. **BILL-3** — Compare deployments and permissions. Use 029’s OSS isolation results. Verify both OSS views omit hosted actions and status calls. Hosted status is local. Recheck quote, admin and revision on change. Exercise refresh, return, sign-out and tenant switch. Portal financial details remain external.

2. **BILL-2, BILL-4** — Use 029’s confirmed first term to reconcile clamped anniversaries, exact boundaries and repeated upgrades. At midpoint preserve $5, add $17 and 37.5 GiB. Another 2 GiB leaves 35.5 GiB and $37 pre-tax. Preserve tighter limits, override provenance, separate seat and storage restrictions, retention warning, downgrade, cancellation and undo.

3. **BILL-4** — Aggregate 100 excess deliveries of 6 MiB at $1/GiB to $0.59. Start new allowances at renewal. During the [24-hour reconciliation window](../design/new_style/usage/anniversary-billing.md#approved--invoice-corrections), attribute late bytes to the original period and rate without consuming new allowance. After the window preserve issued invoices and apply each eligible credit, refund or notified undercharge once. Show actual tax or unavailable status.
