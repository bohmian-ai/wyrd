# Verification storage review

## Task readiness

**READY** for the [eight proposed tasks](tasks/TASK-001-hosted-restart.md#delivery-order-and-shared-evidence)
under [approved revision 1](spec.md). Independent read-only review against
`main` at `efd727694` found no open readiness blockers. Reviewed task
blob prefixes in order were `b7ba9fea6`, `98b9e31ae`, `48c15c170`,
`e4c4a18e8`, `d043f8ee7`, `ff64cf490`, `3f5bdf668`, `6c3a354f9`.

The revised plan closes the earlier dependency and browser evidence gaps.
001 includes approval SQL in the isolated rename and proves takeover.
005 drives group activation only after 002 and 004 supply its inputs.
007 measures server query costs. [008](tasks/TASK-008-activate-storage.md)
checks actual Chromium requests with Status and Verdict open together,
peer filtering, cross-surface journeys and the atomic production cutover.

This review assessed the plan only. Implementation and integrated
acceptance remain open.

## TASK-001

- **Candidate:** `e9d117d51` (repairs of `2becf32d1`, `f7265f106`; base `e973f851e`, `main` `efd727694`)
- **Landed:** PR #320 (`c16b21986` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 3)
- **Closed findings:** F1, F2, F3, F4, F5, F6, F7.
- **Summary:** Isolated prospective `verification_progress` migration (outside automatic discovery), isolated `execution_history` and `executions` Bifrost layouts, grouped lease-fenced pointer advance with unanswered-reply reconciliation, static-dispatch `RunState` host adapters, real-worker restart/takeover/approval-recheck/corruption/terminal-restart journeys, and REQ-015 StatementCapture + seeded EXPLAIN + partition pruning proofs verified clean.

## TASK-002

- **Candidate:** `cf834b099` (repair of `f8186e578`; base `b0b62121a`, `main` `c16b21986`)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `FIX_REQUIRED` (Round 2)
- **Closed findings:** F1, F4.
- **Open findings:**
  - **B1 (REQ-001, F2):** `wire_batch.rs:67-112` excludes sparse-union and run-end children even though pinned Arrow slices/reconstructs them (`arrow-ipc/src/writer.rs:2705-2734`). Account for sliceable children, add regression test, and correct the execution record.
  - **B2 (REQ-015, F3):** `verification_target.rs:190-195` uses `CROSS JOIN LATERAL wyrd.verification_target(...)`, executing the PL/pgSQL lookup per pair and hiding inner plans behind `Function Scan`. Resolve missing targets set-wise and expose actual Card index access in seeded EXPLAIN.
  - **B3 (REQ-005, F5):** `pg_pull_request_reservations.rs:574-626` does not assert that the withdrawn member `m-review` actually received a late staged/acknowledged input after refusal. Add that assertion while keeping zero-selection, unchanged-authority, zero-dispatch, and healthy-sibling controls.
  - **B4 (`AGENTS.md` rustdoc):** Add `///` rustdoc to `const SHARED` (`crates/vala/vala-verify/src/engine/tests/worker/limits.rs:162`) and `HeldFrame` `type Target` (`crates/vala/vala-verify-history/src/chain.rs:162`).
