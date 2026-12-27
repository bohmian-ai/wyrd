---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-verification-storage
spec_revision: 1
requirements: [REQ-001, REQ-003, REQ-004, REQ-007, REQ-010, REQ-011, REQ-012, REQ-015]
depends_on: [TASK-003]
---

# Read the same winner through dedicated and SQL surfaces

Use 003's real publications in [both read paths](../design/notes.md#which-record-answers-each-question).
Replace physical input, event, output and result access in the isolated
composition with the four logical projections. Cover direct delivery here
because it has no queue pointer and its visibility starts at delivery.
Use control/service/direct, server-outbox, inputs, results and Oracle's
existing managed-source enforcement. Follow [shared checks](TASK-001-hosted-restart.md#delivery-order-and-shared-evidence).

## Acceptance

1. **REQ-001, REQ-003–004.** Extend pg_direct_execution with held delivery
   and separate item and byte exhaustion. Count reservations before effects,
   immediate refusal without partial writes, success despite backlog and
   release or transfer through error, cancellation and drain. Inspect actual
   input, outcome and narrow summary, counted loss and zero coordination or
   recovery waits. Compare single and multi-step judgments, citations and
   ordered detail with queued work.
2. **REQ-007, REQ-010–012.** Pause admission and terminal publication
   independently. Compare status, input, progress, invocations, publications,
   compact and detailed reads with competing or incomplete history visible.
   Live reads follow the queue. Published detail follows only the validated
   winner. A terminal conflict fails closed. Exercise fixed SYSTEM reads,
   sensitive checks, revoked and surviving grants after Card deletion,
   unprovable parents, another tenant and exact File downloads.
3. **REQ-003, REQ-011, REQ-015.** Drive Oracle locally and through a peer
   with disjoint grants. Prove direct delivery visibility, published queued
   activation, terminal-only queued progress and winner-only outputs.
   Read output without event permission. Try expressions, counts, joins,
   paging and raw physical access across memory and persisted sources.
   No row or aggregate leaks. Preserve independent approval and evidence
   checks and audit. Pin live and published read costs. Prepare the grant
   reference with these semantics for publication at activation.
