# TASK-004 · Independent review · task-004-04

**FIX_REQUIRED — 9 closed, 3 open.** One implementation regression and two evidence gaps remain.

### Candidate verification

| Check | Result |
|---|---|
| HEAD `02760d6e41a1cd9081dc8d788f5603287e3b69bd` | PASS |
| Manifest SHA-256 `25cd6bb2402648c848f0b112629d300ff44b612544aeab583be8f4d54e2dab9b` | PASS |
| All 63 file hashes, rechecked at completion | PASS |
| Approved spec revision 5 | Confirmed |
| Supplied verification gates | Accepted |
| 75 pre-existing file-size violations | Waiver honored |

Review was restricted to the prior findings and updated closure claims. One independent remediation validator reviewed the candidate. A second reviewer independently confirmed the dashboard regression. No builds or tests were run.

## Implementation defects

| Finding | Status | Closure assessment |
|---|---|---|
| FIND-004-1 | CLOSED | Branch unification preserves concrete types and rejects incompatible expressions. `query/floor.rs:600–612,1111–1134`. |
| FIND-004-4 | CLOSED | Live ticks account for outstanding support reads. `VerifyPage.tsx:394–414`, `ObservePage.tsx:470–471,587`. |
| FIND-004-5 | CLOSED | URL cursors persist, and exact producer mismatches no longer select another attempt. `ExecutionPage.tsx:224–259,299–355,1007–1098`. |
| FIND-004-7 | CLOSED | Slot-only projection and SQL pagination bound the member response. `control/search.rs:787–907`. |
| FIND-004-10 | CLOSED | Group selection detects histograms within the two-read budget. `observe/service.rs:1413–1432,1487–1502`, `pg_observe.rs:922–960`. |
| FIND-004-11 | CLOSED | Originating filters and typed Trace highlights remain intact. |
| FIND-004-12 | **OPEN** | Layout-only saves avoid execution, but same-dashboard revision changes can display stale results. |
| FIND-004-13 | CLOSED | Target changes clear prior state and prevent saving during hydration. `QueryPage.tsx:183–208,248–275,430–448,794`. |
| FIND-004-14 | CLOSED | Paired asset IDs and positive revisions remain enforced. |

### FIND-004-12 — REGRESSION

`DashboardPage.tsx:64–69,113–162,233–239,373,417–420`

Open dashboard D at revision 1. After revision 2 changes a query under the same panel ID, follow D’s unpinned Recent link. The SPA preserves the mounted component, and `execRevision` resets only when the dashboard ID changes. Revision 2 can therefore display revision 1 results.

This reintroduces the original revision-pairing defect from `task-004-01/verdict.md:124–130`.

**Correction:** Restrict execution reuse to confirmed layout-only saves. Verify that changed inputs on a same-ID revision transition refresh results, while layout-only saves issue zero executions for loaded, pending and failed states.

## Evidence gaps

| Finding | Status | Closure assessment |
|---|---|---|
| FIND-004-6/15/18 | **OPEN** | Browser assertions remain insufficient for approval recovery, independent filtering, stale Metrics responses and later-page Trace selection. |
| FIND-004-8/17 | **OPEN** | Populated budgets improved. EXPLAIN assertions still cannot establish physical pruning across the required operations. |
| FIND-004-16/17 | CLOSED | Production lookup and cleanup shapes, batch 500, intended indexes and exclusion of sequential scans and sorts are covered. `pg_observe.rs:200–231,345–419`. |

### FIND-004-6/15/18 — EVIDENCE_GAP

- **Execution:** `board.integration.test.ts:826–878` exercises Cancel recovery. Approval recovery, cursor/Back and exact publication reload remain unproved in Chromium. Server approval tests cannot substitute under `spec.md:26`.
- **Verify:** `239–273,691–733` distinguishes Subject, but every matching failed execution is completed. Removing WHERE still returns the same 11 rows.
- **Metrics:** `88–122,1187–1206,1230–1248` holds requests before dispatch and does not establish late-response delivery or isolation before workspace B resolves.
- **Trace:** `1432–1457` genuinely proves 10,001 tied spans, retry and virtualization. The journey opens the trace root without exercising the required later-page deep link.

Extend these existing journeys with discriminating fixtures and observable assertions. Correct `acceptance.md:390,498` accordingly.

### FIND-004-8/17 — EVIDENCE_GAP

`pg_verify_search.rs:466–550` searches one unfiltered EXPLAIN response for tokens across logical and physical plans. An unpruned physical scan can pass because predicates appear elsewhere. The negative controls remove SQL clauses entirely.

Compare filtered and plain plans for the list, both charts, verdict facet and group. Assert scan-local bounds, checkpoint join keys and bounded physical ordering as required by `acceptance.md:501` and `spec.md:202`.

Retain the improved populated drift and support-operation budgets.

## Remediation boundary

Limit the next round to **FIND-004-12, FIND-004-6/15/18 and FIND-004-8/17**. Preserve all nine closures. Correct the corresponding task and acceptance claims, including the distinction between unit-only and HTTP predicate evidence at `TASK-004-investigation.md:148`.

The workspace is read-only. This report is delivered inline, and the existing empty `review/task-004-04/verdict.md` remains unchanged.

VERDICT: FIX_REQUIRED