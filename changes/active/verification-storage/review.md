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

- **Candidate:** `04a07a7e2` (repairs of `f8186e578`, `cf834b099`, `6ea5259a9`; base `b0b62121a`, `main` `c16b21986`)
- **Landed:** PR #321 (`fb7306cef` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 4)
- **Closed findings:** F1, F2 (B1), F3 (B2, B2.1), F4, F5 (B3), B4.
- **Summary:** `submit_history` admission generalized across submissions, schedules, and PR reservations with multi-frame pre-reservation, post-commit/pre-response interruption & midnight retry proof, held-ACK PR refusal/cancellation/supersession races, set-wise `VerificationTargets::read_many` with `wyrd.verifier_readiness` parity, hosted `action_bound`/`check_bound`/`TenantEvidence::consumed_by` first-consumer attribution, Oracle encoded frame splitting with deadline enforcement, and `HeldFrame` pre-allocation/ownership-bound recovery memory verified clean.

## TASK-003

- **Candidate:** `c5c7fce32` (base `90c2037f8`, `main` `fb7306cef`)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `FIX_REQUIRED` (Round 1)
- **Open findings:**
  - **F1 (REQ-010, REQ-015):** `runner/publication.rs:39-44,265-274` reserves all publishable rows in a 64-row page at once, which permanently stalls on the minimum supported Scribe outbox (39 items / 29 reservable). Stage within actual reservable capacity (supporting partial-page staging) and add one focused regression with a genuinely constrained publisher outbox (> reservable share pending, eventual drain, zero graph retries).
  - **F2 (REQ-009):** `a_completion_whose_reply_is_lost_settles_once` counts all trigger rows with `status = 'completed'`, conflating publication clears with repeated completion. Distinguish completion writes from clears and assert the injected reply loss was consumed and a retry completion reached PostgreSQL.
  - **F3 (REQ-015):** Publication budget probes in `publication.rs:738-814` and `pg_verification_progress.rs:806-901` lack a known-lookup positive control and only lower-bound `reads.len() >= pages`. Add a known-lookup positive control, distinguish useful publication pages from subsequent polling, and pin exact PostgreSQL and Bifrost per-page bounds at 1 and 50 executions.
