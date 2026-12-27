---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-005, REQ-009, REQ-010, REQ-011, REQ-012, REQ-013, REQ-014, REQ-015]
depends_on: [TASK-002, TASK-004]
---

# Preserve downstream decisions while publication lags

Join 002's origins and 004's authorized reads on the same isolated
[execution history](../design/notes.md#activation-and-acceptance). The
[shared checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence)
apply. Drive the existing groups, scheduler, github_delivery and analytics
consumers against deliberately reordered records. A final verdict alone
cannot detect a shifted window, duplicate delivery or dropped source.

## Acceptance

1. **REQ-003, REQ-005, REQ-010, REQ-013, REQ-015.** Extend
   pg_verification_groups under the scheduling lock. Include repeated slots,
   missing values, staged inputs later refused, competing private candidates
   and duplicate summaries. Vary visibility and scheduling ACK around the
   exclusive cutoff. Check actual ordered source and result IDs, first ingest,
   tie-breaking and later cumulative inclusion. Only supplied inputs and
   qualifying summaries schedule activity. Preserve concurrent generations.
   Hold selected detail incomplete at and beyond five minutes by database
   time. Verify pending then one atomic snapshot-incomplete refusal without
   evaluation, authority or dispatch. Capture source selection cost.
2. **REQ-005, REQ-009, REQ-011–012, REQ-014–015.** Extend the real PR
   signoff and reservation journeys through green CI, approval, restart
   and identical receipt retry. Verify one execution, one occurrence, one
   approval receipt and extraction from selected output without reacquisition.
   In github_delivery withhold one outcome, observe pending before retry,
   restart and count only the missing send. Re-park, change PR
   generation and revoke access. Check first outcome, safe metadata, report
   reference, cancellation at the same pair and cancellation by reservation
   without input. Neither delivery advances progress. Pin delivery checks.
3. **REQ-001, REQ-003, REQ-010–012, REQ-015.** Exercise
   wyrd-server-analytics query/executions, Verify search and facets, Home,
   Drift, binding, group verdict, reports and Operator status. Cross UTC
   midnight with late publication and conflicting arrival order. Compare
   membership and ordering against known admissions and finishes. Extend
   pg_verify_search's progressive reads and scan plans, including the
   specified warm and cold request counts, closed facets and batched labels.
   Verify ordinary callers still use the current hosted format until 006.
