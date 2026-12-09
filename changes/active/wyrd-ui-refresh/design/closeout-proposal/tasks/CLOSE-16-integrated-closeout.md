---
id: CLOSE-16
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-15]
---

# Verify integrated closeout against every approved reference

## Outcome and scope

Every UI-refresh page plus verification-workflow UI; RUM and expiration approved no-mock references.

This is a draft, not implementation authorization. All P decisions/spec/tasks must already be approved and task reviews passed. Maintainer owns final review.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Every UI-refresh page plus verification-workflow UI; RUM and expiration approved no-mock references.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

No new panel SQL or source features. Use the completed task query catalogue and actual statement/plan evidence. Do not reopen approved choices during evidence collection. A newly observed defect names its affected requirement, user-visible result and smallest correction; after the review threshold the maintainer chooses the next step.

## Exact deletions and tests to rewrite

No additional core deletion outside the specific scope above. Historical source/assertion dispositions are in delete-list.md; never delete historical records.

One integrated run of required format/lint/UI/codegen and gate, browser walkthrough, evidence ledger bound to candidate. Do not initiate final review automatically.

## Named branch salvage

None. In particular, no TASK-001 branch hunk enters core. The previous task may already supply shared kept behavior.

## Ordered acceptance and execution evidence

Implement cohesive behavior, then record actual focused commands/results and candidate identity here. Do not manufacture RED from environment or build failures. Use existing runners and StatementCapture. Scenarios define coverage, not a forced order or a new framework.

1. Confirm every task's passed review refers to code present in the integrated candidate and each P decision has its approved spec disposition.
2. Run mise run fmt, mise run lints, mise run ui:check, mise run codegen:check and mise run gate once on the integrated candidate. Record exact outputs and failures, using gate's journey results instead of repeating broad aggregates without cause.
3. Walk every page against the approved mocks in light/dark and narrow/wide layouts. Include filters, cursor/reload/Back, pending/denied/empty/error states, exact pins, declarations and Open in Query. Use the approved RUM/expiration references where no mock exists.
4. Check every changed read's two-size statement capture and storage-specific EXPLAIN evidence from its owning task; do not rerun every plan when source/candidate equivalence already proves it unchanged.
5. Hand the explicit immutable base/target, spec/task verdicts and integrated execution evidence to the maintainer. They initiate wyrd-change-review; this task does not initiate it or mark the change complete itself.

## Verification and handoff

Future execution only; none is claimed in this draft. Discover the owning mise task/selector before running the focused test. UI source changes require mise run ui:check; schema/generated contract changes also require mise run codegen:check. Use the narrow relevant Rust/PostgreSQL/Bifrost lane during implementation, not gate per scenario. No benchmark, new harness, ignored/weakened test or synthetic host load. Full aggregate and journey evidence is collected once in CLOSE-16.

Return implemented with exact behavior/verification evidence and limitations. Maintainer initiates review. Findings first compare the mock and plainness, name the user-visible defect or growing budget, and state the plain fix. After two FIX_REQUIRED rounds stop and escalate; do not automatically generate a third remediation or alter approved design.
