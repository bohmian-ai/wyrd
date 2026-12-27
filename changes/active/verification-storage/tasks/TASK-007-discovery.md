---
id: TASK-007
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-010, REQ-012, REQ-015]
depends_on: [TASK-004]
---

# Preserve discovery windows and query costs

Use 004's authorized records in wyrd-server-analytics query/executions
and the binding and Drift readers under the [consumer design](../design/notes.md#activation-and-acceptance).
Use [focused checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).

## Acceptance

1. **REQ-001, REQ-003, REQ-010, REQ-012.** Cross UTC midnight with late,
   reordered summaries. Compare exact membership and ordering for Verify
   admission, Home finish, Drift and latest admitted binding. Detect a
   missing previous-day admission or duplicate loser.
2. **REQ-015.** Extend pg_verify_search's progressive read and seeded plan
   assertions for server statements, batched labels, catalog reads, facets
   and pruning across admission days. Check Home and Drift discovery costs.
   Manually issued requests cannot prove browser traffic. 008 owns that proof.
