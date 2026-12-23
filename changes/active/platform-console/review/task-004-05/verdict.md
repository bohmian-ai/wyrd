# TASK-004-05 — Independent review

**FIX_REQUIRED — 9 prior closures preserved, 3 findings remain open.**

### Candidate verification

| Check | Result |
|---|---|
| HEAD `02760d6e41a1cd9081dc8d788f5603287e3b69bd` | PASS |
| Manifest SHA-256 `9ba1cb2d8ae003a7fde31483a090dbbd29b5ee3486afca4ebf49ae767edd7c13` | PASS |
| All 64 file hashes, rechecked at completion | PASS |
| Approved spec revision 5 | Confirmed |
| Supplied verification gates | Accepted |
| 75 pre-existing file-size violations | Waiver honored |

One independent remediation validator and two focused reviewers examined the disputed paths. No builds, tests or fresh discovery were performed.

## Closure assessment

| Finding | Status | Assessment |
|---|---|---|
| FIND-004-12 | **OPEN** | Same-ID revision navigation can still display unrelated execution results. |
| FIND-004-6/15/18 | **OPEN** | Execution, Verify and Trace pass. Metrics isolation remains insufficiently demonstrated. |
| FIND-004-8/17 | **OPEN** | All ten plans and three controls execute. Physical pruning and bounded ordering remain insufficiently demonstrated. |

All nine previous closures remain closed, including FIND-004-16/17.

## FIND-004-12 — REGRESSION

`DashboardPage.tsx:135–170,246–250,384,428–433`

The revision set records which revisions resulted from layout saves without recording their equivalent execution revision.

A supported navigation sequence exposes the defect.

1. Open pinned revision 1, displaying `42`.
2. Follow Recent to revision 2, displaying `77`.
3. Save a layout change as revision 3.
4. Navigate Back to revision 1, then Forward to revision 3.

Revision 3 remains in `layoutOnlyRevisionsRef`, so execution revision 1 survives the Forward transition. The dashboard can display `42` under revision 3.

The separate pinned/latest cache entries and same-component navigation support this sequence. See `queries.ts:228–231,799–809`, `WorkspaceShell.tsx:298–307` and `router.tsx:255–261`.

`board.integration.test.ts:1783–1832` proves the loaded save and one-way refresh. It does not exercise this history sequence or pending and failed layout saves.

**Correction:** Associate each confirmed layout-only revision with its equivalent execution revision. Exercise Back and Forward without remounting, and assert zero executions for loaded, pending and failed saves.

## FIND-004-6/15/18 — EVIDENCE_GAP

The following Chromium improvements pass independent inspection.

- Approval refusal and dropped-response recovery.
- 207-row Invocation pagination, reload and Back.
- Exact Publication coordinates, reload and mismatch.
- Three independently discriminating Verify filters.
- Later-page Trace deep link, retry, scrolling and virtualization across 10,001 tied spans.

See `board.integration.test.ts:775–834,992–1097,1657–1690`.

**Metrics remains open** under `spec.md:208` and `acceptance.md:390`.

- `159–175` signals completion even when fetching fails and suppresses fulfillment errors.
- `1406–1418` checks chart labeling shared by both series, allowing stale data to pass.
- `1450–1470` releases A before B without establishing identical inputs or successful late delivery.

The workspace switch replaces the document at `AccountPage.tsx:251–253`, making cancellation materially relevant.

**Correction:** Establish matching inputs, verify clearing while B is unresolved, resolve B first, then demonstrate successful late A delivery and assert data-specific isolation. Correct the corresponding evidence claims.

## FIND-004-8/17 — EVIDENCE_GAP

`pg_verify_search.rs:430–468` now establishes all four branch-unification expressions through live HTTP rejection, stable error codes and zero Oracle submissions.

The remaining EXPLAIN gap is concrete.

| Location | Missing proof |
|---|---|
| `pg_verify_search.rs:556–592` | A fused `VortexTopKScanExec` containing `fetch=` receives credit for both physical input bounds without inspecting its predicate. |
| `fused/top_k_scan.rs:1089–1100` | The renderer exposes fetch and ordering information but no predicate. |
| `pg_verify_search.rs:655–682` | An unbounded sort beneath a global limit can pass. Only the first sort is inspected. |
| `pg_verify_search.rs:866–900` | Any audit error satisfies the controls, allowing logical rejection to mask missing physical enforcement. |

`spec.md:202` explicitly requires evidence of pruning beyond a row limit.

**Correction:** Observe actual fused scan predicates, check every relevant sort, and require each negative control to fail for its intended reason at the applicable plan layer. Preserve the ten-operation matrix and existing HTTP coverage.

## Remaining remediation

Keep the next round restricted to these same three findings. The implementation regression and evidence gaps arise within previously established requirements. No expanded discovery or new product requirements are warranted.

The workspace is read-only. This report is delivered inline. The existing empty `changes/active/platform-console/review/task-004-05/verdict.md` remains unchanged.

VERDICT: FIX_REQUIRED