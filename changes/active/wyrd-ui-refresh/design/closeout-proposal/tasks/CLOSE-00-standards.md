---
id: CLOSE-00
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: []
---

# Apply approved closeout standards

## Outcome and scope

No UI panel or SQL changes. Reconcile only the approved authority wording and superseded notices.

This is a draft, not implementation authorization. A1-A6 and D1 are settled; no P decision is needed to restate them.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

No UI panel or SQL changes. Reconcile only the approved authority wording and superseded notices.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

## Exact approved wording and supersession

Apply A1 to implementation-plan.md, Maintainer hard rules item 2:

> Use common sense when writing SQL. A page lookup is a plain SELECT: WHERE on tenant, time range and the stamped columns, GROUP BY, ORDER BY, LIMIT. One query per panel is better than one giant packed query. For example, never merge panels with GROUPING SETS or flag columns that code then splits apart. The page's query count must not grow with the number of rows; it does not need to be minimal.

A2, AGENTS.md Reads have budgets:

> Budgets are ceilings, not targets; a plain query per panel is preferred over packing reads to lower the count.

Retain two-size StatementCapture. PostgreSQL EXPLAIN shows its intended index without a full scan; Bifrost EXPLAIN shows partition and file pruning on time/stamped columns. Drop Bifrost's without-a-sort demand.

A3, AGENTS.md Code:

> UI and page SQL never compensate for a storage guarantee (duplicate rows, missing columns); fix it at the owning Bifrost or server component.

A4, this change's review instruction: check mock and plainness first; each finding names a user-visible defect or growing-budget violation and writes the plain fix; a proof gap is FIX_REQUIRED only if behavior is in doubt; stop after two FIX_REQUIRED rounds and escalate. The maintainer owns any optional skill edit; do not change skills here.

A5: mark old read tables replaced, do not rewrite historical packets. Add to AGENTS.md Changes:

> Page task packets list each mock panel and its plain SQL; implementers do not write SQL designs into packets.

A6, record the approved review/diagnosis boundary for this change:

> Before an implementer acts on a reviewer's or diagnostician's proposal that adds a table, migration, engine change, public contract or filter field, or test harness, present it to me for approval. Fixes to page SQL use the approved plain query; they never add new SQL machinery.

Do not claim the external personal preference was updated; propagation remains maintainer-owned. Do not change a skill or external preference in this task.

D1, spec.md REQ-005 request clause at :135-140, after maintainer specification approval:

> Requests, errors and latency count root spans (parent_span_id IS NULL), attributed to the root span's stamped service_name, service_version and deployment_environment. Service and environment selections are WHERE predicates on those columns. Every figure on the page sums the same rows.

Remove Binds.roots owner wording, child-trace selection and count-root-identities-once from that clause. Mark the superseded records listed in delete-list.md, Superseded records and packet sections, including implementation-plan.md:544's one-joined-query clause. Keep the PR table, Oracle and recovery decisions. Replace old per-task-worktree/merge directions with sequential work in the core checkout, without performing Git actions. Evidence: design/closeout.md, A1-A6/D1/D3 and current working-model ruling.

No SQL is introduced. Panel/EXPLAIN acceptance is inapplicable to this authority-only task.

## Exact deletions and tests to rewrite

No additional core deletion outside the specific scope above. Historical source/assertion dispositions are in delete-list.md; never delete historical records.

Read the changed authority text and compare it literally with the approved wording; no build/test for prose-only edits.

## Named branch salvage

None. In particular, no TASK-001 branch hunk enters core. The previous task may already supply shared kept behavior.

## Ordered acceptance and execution evidence

Implement cohesive behavior, then record actual focused commands/results and candidate identity here. Do not manufacture RED from environment or build failures. Use existing runners and StatementCapture. Scenarios define coverage, not a forced order or a new framework.

1. Approved wording matches A1-A6 and D1; no settled ruling is reopened.
2. Every superseded record/read-table section gets a forward disposition, not a fabricated PASS or deletion.
3. The revised spec has explicit maintainer approval before page implementation. All new packets say core checkout, sequential work, no old branch merge.

## Verification and handoff

Future execution only; none is claimed in this draft. Discover the owning mise task/selector before running the focused test. UI source changes require mise run ui:check; schema/generated contract changes also require mise run codegen:check. Use the narrow relevant Rust/PostgreSQL/Bifrost lane during implementation, not gate per scenario. No benchmark, new harness, ignored/weakened test or synthetic host load. Full aggregate and journey evidence is collected once in CLOSE-16.

Return implemented with exact behavior/verification evidence and limitations. Maintainer initiates review. Findings first compare the mock and plainness, name the user-visible defect or growing budget, and state the plain fix. After two FIX_REQUIRED rounds stop and escalate; do not automatically generate a third remediation or alter approved design.
