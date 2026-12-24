---
id: TASK-023
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-4, Q-1, AC-5]
depends_on: [TASK-004]
---

# Inspect Gateway costs and enforce principal budgets

Extend `GatewayAdministration`, usage projections and existing in-memory admission and settlement. Use principal IDs from 002. Supply configuration, controls and one bounded summary to 025, and a controlled call to 024.

**[Focused proof](README.md#focused-checks)** — Focus `wyrd-server-gateway` PostgreSQL administration and invocation cases and Board. Use the [Gateway read table](../design/product-reads.md#gateway) and existing budget controls.

## Acceptance

1. **ADM-4** — Load deployments from configuration alone. Hold or refuse one Overview panel and observe successful siblings. Page models and principal choices with real cursors and frozen bounds. Keep drafts and saves independent.

2. **ADM-4** — Edit fallback, pricing and workspace, role, User and Service account budgets. Reject duplicate subject, target and UTC period. Default to Report only. A budget never authorizes invocation.

3. **ADM-4** — Drive controlled calls. Compare admitted, refused and unpriced results, spend, exhaustion, freshness and historical rates. Supply count and cost together without fetching full panels or additional principal data.
