---
id: TASK-001-R2
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
parent_task: TASK-001
requirements: [REQ-001, REQ-004]
remediates: [FIND-TASK-001-17]
---

# Remove Model Drift owner-Service fan-out

An engineer opening a Model reused across Services should see the same authorized recorded drift and attributed telemetry without one full Card request per drift owner. Correct the Model loader's new owner-context reads under implementation-plan.md Maintainer hard rule 2.

Reviewed candidate: 60d6749aa913f0851a594ed1de86ad44716f1559. Cumulative base: 0fcf7c6da. Prior candidate: a997f3a5a6e539013739f8e8c362852c005b801f. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-001-core-pages.md. Finding diagnosis is recorded once in findings-validation.md, FIND-TASK-001-17.

## Correction boundary

Own UI/src/lib/subject-host.ts and its Model Drift consumer in cards/detail/SubjectOverview.svelte, within crates/wyrd/wyrd-server/wyrd-ui. Reuse the existing drift and telemetry owners and the existing ui-pages.test.ts query-count regression. You are not alone in the codebase; preserve others' edits and the immutable review records.

The current driftBindings function maps distinct workload UIDs to individual cards.get_by_uid requests. Each becomes a separate session HTTP read. A five-owner cap and concurrent execution do not satisfy the no-N+1 rule. The one-owner fixture misses this behavior.

The smallest sufficient correction is to delete the optional owner-context lookup and use the maintainer-accepted last-30d Drift note. Preserve actual Verifier names in the recorded report, scores, thresholds, verdicts, source SQL and exact Model selection. The standing implementation-plan ruling explicitly permits this presentation; restoring it does not reopen FIND-TASK-001-10. If context remains, obtain it set-wise at the existing authorized owner and prove that reads do not grow per owner. A new public batch API is not required. Card summaries alone do not contain Service binding declarations and cannot manufacture cadence.

Preserve tenant/session authorization, explicit missing/denied/error states, the two pruned Bifrost reads, Model/Data declaration and artifact behavior, the existing set-oriented Verifier naming, and exact Query handoffs. Do not add a separate workflow, inferred cadence, fabricated relationship, benchmark, or broader context guarantee. Data and other page behavior are not redesign scope.

## Observable closure

1. FIND-TASK-001-17; REQ-004 and hard rule 2: extend the existing Model query-count regression with retained drift rows from several distinct owner-Service UIDs, including more than the old five-owner cap. Loading the exact Model issues two Bifrost queries and no per-owner Card reads. If context is retained, assert a fixed set-oriented read count and owner-authorized results instead. Use the existing production loader/unit runner; do not add a new test harness.
2. FIND-TASK-001-17; REQ-001/004: the Model keeps real drift evidence and actual Verifier names while displaying the accepted read horizon, or its authorized retained context. Missing/denied owner information must not blank drift or telemetry or turn absent evidence into healthy zeros. Adjust the existing focused component/browser assertions affected by removal of the optional context; keep the established real-server Model/Data journey and its ordinary-result crowd-out, artifact permissions and exact-version checks.
3. Record the corrected page-query audit and any mock difference under the original task's existing S01b/S03a/S04b evidence. Identify the accepted standing ruling rather than claim arbitrary parity.

## Verification

Discover the owning tasks in mise.toml. Use the existing focused runner:

    mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'Home, Service, Model and Data overviews read Bifrost a fixed number of times, each read pruned by its time column'

Run the existing affected Model/Data browser journey through scripts/postgres/with-test-postgres.sh with WYRD_UI_INTEGRATION=1 and WYRD_LOG=info, selecting 'Model and Data pages show'. Run mise run ui:check as the mandatory UI check. Record exact selectors, results and source candidate in the existing task evidence. Reuse valid prior results for untouched inputs. No full journey aggregate, Rust rebuild or codegen run is required solely for deleting host-only optional reads; run additional owner checks only if the chosen correction changes their inputs.

No production changes beyond the owner-read defect are required. Existing findings 1–16 and revision-4 removals are not fresh implementation scope.
