# Revision 4 independent acceptance validation

**ACCEPTANCE_FIX_REQUIRED** for one remaining test boundary. The approved Account-only exception resolves the prior contract issue. All other prior findings close at planning level.

Citation-engine WORKING_TREE at `f48f359877830303c9468ed8de91a173066cd519`, untracked packet excluding review, sorted SHA-256 manifest `1bf9811bfb5be2b9e7f0cf1204ac1cfcc53f7c1b5659c10370c80e804ed0599f`. Source in ../platform-console-spike at `2e3712c5bb076bae572a68610d93b67b437ddbdf` with no tracked delta. UI paths below start in wyrd-ui, server test paths in wyrd-server/tests/integration. T1 and T2 mean TASK-001 and TASK-002. Applied revision 4 scope, decisions 11–12, browser authority at architecture/wyrd-security-posture.md:664–671 and the decision-complete tasks and executable acceptance rules.

## Closure matrix

| Prior ID | Requirement and revised proof | Planned status |
|---|---|---|
| FIND-TASK-001-1 | REQ-027, AC-021. T1 §2 and spike-checks.md:160–222 supply independent pending approval and held work (pg_github_pull_request_extraction.rs:1459–1515), publication tools (pg_durable_verifier_work.rs:2236–2259), producer, bytes, persisted occurrence and real continuation. packages/ui/src/lib/execution.ts:236–257 reads 200 at step selection. The narrowed proxy run is excluded from counts. | PASS |
| FIND-TASK-001-2 | REQ-028, AC-022. T1 §3 replaces the single-binding check in scripts/dev/review_repository.py:74–134 with 51 distinct bindings and a fresh explicit request (src/components/github/pull_requests.rs:390–413). More and First check actual IDs, pin state, child cursor and history reuse against packages/ui/src/lib/observe.ts:1861–1896 and ReviewSets.tsx:241–250. Separate board history continuation. | PASS |
| FIND-TASK-001-3 | REQ-030, AC-024. T1 §4 exercises pointer exit while focused, distinct pending IDs, release, Resume and scope reset at app/lib/board.ts:198–234, including Observe reuse. | PASS |
| FIND-TASK-001-4 | REQ-033, AC-027. T1 §5 holds tenant, URL and predicate fixed across viewers. identity_ui_e2e.rs:990–1062,1205–1239 supplies beta-prompt and pull work. pg_browser_sessions.rs:1311–1395 and vala-bifrost-redux/src/oracle/mod.rs:4662–4689,4744–4765 support the restricted family. Direct positive rows, withheld IDs, counts and delayed support are checked. | PASS |
| FIND-TASK-001-5 | REQ-029, AC-023. T1 §7 controls the BFF clock read at tenant-home.tsx:45–51, compares a successful empty range to two roots and checks one bound trend. identity_ui_e2e.rs:959–989,1020–1062 provides the root, stable Prompt and failure inputs for exact links and prerelease checks. | PASS |
| FIND-TASK-002-1 | REQ-003/034, AC-028. T2 §1 covers static identity, 390px, separate tabs and live switching within board.integration.test.ts:602–615 counts. Dead target proof below. | FAIL · REVISED |
| FIND-TASK-002-2 | REQ-005, AC-003. T2 §2 exercises tenant-layout.tsx:365–374 and tenant-settings-account.tsx:252–257 through the same Account action, re-entering as the same user before checking both scopes. Ordinary switches retain entries. | PASS |
| FIND-TASK-002-3 | REQ-016, AC-013/028. T2 §7 compares directed pairs including the disconnected cycle and absent parent, using original IDs retained by packages/ui/src/lib/observe.ts:2260–2303. Checks selection, detail and zero view-only reads. | PASS |
| FIND-TASK-002-4 | REQ-004/034, AC-002. T2 §9 binds the sweep to app/routes.ts, including parameterized pages, pull index, changed dashboard, obsolete trace query, tenant-settings-index.tsx:4–6 redirect and pg_experiment_ui_e2e.rs:771 runner. | PASS |

## Residual proof gap

**FIND-TASK-002-1 · REVISED · EVIDENCE_GAP.** Spec:221–225,599 requires refusing a stale Account choice with an expired session. T2:127–130 logs B out in another tab sharing the same browser context. That removes B’s cookie. app/lib/server/auth/browser-sessions.ts:330–345,356–371 then returns before checking B with the server. A switch that trusts any present cookie could pass both this and the live case. production-auth.integration.test.ts:499–503,683–688 switches only to absent or live targets. Its revoked-session checks at 726–765 cover other entry points.

Keep the stale form in the original context and invalidate B while its cookie remains presented. An isolated second context signing out B with the same session in memory exercises the same server refusal as expiry (src/auth/browser.rs:496–524, pg_browser_sessions.rs:373–391). Pair with that actual expiry control. On submission require the selected B lookup returning 401, B login and cookie clearance, A still usable, no B records and no B choice on reloading A Account. Keep the existing Account and shell read budgets. No production or Rust change is needed.

Carry forward the [revision 3 matrix](../rev3-spike-acceptance/verdict.md#scoped-verdict-matrix) for unchanged paths, with the rows above replacing affected evidence. The changed controls use existing integration owners and remain subject to the combined checks and login companion approval. No implementation, runtime observations or TDD history were supplied or assessed.
