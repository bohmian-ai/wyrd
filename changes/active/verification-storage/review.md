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

- **Candidate:** `6ea5259a9` (repairs of `f8186e578`, `cf834b099`; base `b0b62121a`, `main` `c16b21986`)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `FIX_REQUIRED` (Round 3)
- **Closed findings:** F1, F4, B1 (F2), B3 (F5), B4.
- **Open findings:**
  - **B2.1 (B2 / REQ-015):** `READ_MANY` in `crates/wyrd/wyrd-sql/src/queries/verification_target.rs:104-133` omits `OR c.status NOT IN ('active', 'deprecated')` from its readiness `CASE`, accepting `pending`/`failed`/`expired` Verifiers that `wyrd.verifier_readiness` refuses. Add that predicate and extend `targets_read_together_agree_with_each_alone` with `pending`, `failed`, and `expired` Verifiers expecting `verifier_unavailable`.
