---
id: TASK-005-R3
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 10
requirements: [REQ-016]
original_task: TASK-005
findings: [FIND-TASK-005-2]
---

# Charge the complete citable inspection result

An Agent opening an image or table must keep the returned citation IDs inside
the same shared memory budget as the content they accompany. Finish that
accounting handoff without changing the now-working citations, saved source
mappings or tenant isolation.

## Subject and existing authority

Read [verdict](verdict.md), [validated remaining finding](findings-validation.md#retained-finding),
the original [TASK-005](../../tasks/TASK-005-artifact-inspection.md), and revised
[R2 task](../task-005-r1-2461eb4c8-20261126/TASK-005-R2-finish-resource-and-citation-custody.md).
The reviewed candidate is the uncommitted worktree on
`2461eb4c8bd63fa960c3633ee1ce826a5a5cd581`, identified by the verdict's
2,922-file SHA-256
`60c579e6df0c5b59c2c95ee054a083b6facead217980ded9f3f7b6f401816edd`.
The original base is `512b8cbbab58d2043be9fb2c37a1506756d6d189`.

The revision-10 label preserves the existing task assignment. This is the
original REQ-016 shared-memory invariant under the committed approved contract
and recorded maintainer decisions, not another product or storage change.

## Root cause and correction boundary

R2 now retains admitted content charges through session lifetime and reserves
PDF parsing before materialization. However selection accounting finalizes the
image/table charge before `Invocation::cite` clones reference IDs into the
returned payload. `Delivered::keep` holds that earlier charge with no growth
for the IDs. Workspace reference issuance charges the separately stored
Citation, not those returned strings. Text already reserves reference space.

Complete accounting at the existing selection/citation/retained-result owner
so all returned reference strings are reserved before materialization and
remain charged with their values. Reuse the current ByteCharge/ByteLedger,
Delivered lifetime and Busy propagation. Apply one complete-payload rule across
the affected content kinds rather than another arbitrary envelope or
caller-specific multiplier. Keep the stored citation collection's accounting
distinct, avoiding both omission and double charging. Helpers and control flow
remain implementation-owned.

This is a process-memory defect. Existing capped result serialization already
refuses a response that exceeds the per-call byte limit; do not add a second
result-limit finding or new pagination behavior.

## Observable closure

Extend focused hosted owner tests through citation issuance, not Selection
alone. Open an exact image and a bounded table, retain their completed citable
results, and establish that their actual returned reference IDs are included
in the held content charge beside the separately charged citation collection.
Retain equivalent text coverage so the shared rule stays consistent.

With capacity sufficient for the content and stored citations but insufficient
for the returned IDs, issuance/finalization must refuse Busy before delivering
content to the model. Use the existing real hosted capacity-negative boundary
for the no-delivery assertion. Keep the already-passing session-drop/abort
release and no-image-on-capacity-refusal proof; failure paths using the same
owner drop do not require redundant scaffolding. Repeated citable reads must
not accumulate uncharged ID strings.

Preserve the closed schema/GIF/cursor/PDF/TIFF, foreign-tenant handle, image/table
citation and recorded consumed/attachment mapping behavior. No new ledger,
capture store, persisted field, locator type, dependency, benchmark or historical
RED recreation is required.

## Focused verification and handoff

Use existing hosted resource/citation tests and the hosted Artifact integration
fixture. Confirm actual affected/new test names and run exact selectors through
the existing mise runners; these are shapes, not claimed executions:

```bash
mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=<confirmed-citable-result-accounting-test>)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-server --test integration -E "test(=<confirmed-hosted-capacity-test>)"'
```

Run the existing focused citation journey only if its producer/consumer path
changes. Apply Rust fmt/lints, changed Python checks if applicable, and contract
or docs checks only when their owners change. Record assertion locations,
exact commands, results and candidate identity in place. No broad aggregate
or full journey suite is added by this task.

Return evidence to the caller; do not initiate another review or commit, push,
merge or deploy without the caller's instruction.
