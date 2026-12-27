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

- **Candidate:** `f7265f106` (repair of `2becf32d1`; base `e973f851e`, `main` `efd727694`)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `FIX_REQUIRED` (Round 2)
- **Closed findings:** F1, F2, F3, F5, F6.
- **Open findings:**
  - **F4 (REQ-007, REQ-008):** `faults.rs:99-144` uses a 15s timeout on the first worker and 5 minutes on the replacement (`site.worker()`), extending the execution deadline; run the racing approval recheck with the same execution timeout on both workers without manually mutating `next_attempt_at`.
  - **F7 (`AGENTS.md` rustdoc):** Add rustdoc (`///`) to `const LIMIT` and `const READ` in `crates/wyrd/wyrd-sql/src/queries/verifier_executions/progress.rs:521-524`.
