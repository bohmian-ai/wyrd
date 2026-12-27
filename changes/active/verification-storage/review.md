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

- **Candidate:** `f8186e578` (base `b0b62121a`, `main` `c16b21986`)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `FIX_REQUIRED` (Round 1)
- **Open findings:**
  - **F1 (REQ-006):** Reader reserves a fixed 2 MiB window that does not cover full IPC/decoded columns/framing before allocation, and `ScribeFrames` releases the last frame's charge on drop/next even while the caller still owns the frame. Reserve conservatively pre-allocation, tie returned-buffer charges to ownership/transfer, and prove charges stay live across cancellation until buffers actually drain.
  - **F2 (REQ-001):** `bifrost-oracle/src/oracle/query_stream.rs` skips the absolute deadline check when emitting buffered split remainders (`next`). Enforce the deadline before emitting buffered remainders and test a real encoded multi-frame stream across deadline expiry and cancellation.
  - **F3 (REQ-015):** `github_pull_requests.rs::stage_histories` awaits `resolve` per member in a loop (50 cold targets = 50 sequential queries). Reuse resolved reservation data or batch missing target resolution at its owner, and measure cold handoff at 1 and 50 distinct members (known lookup, expected results, waves).
  - **F4 (REQ-005):** `pg_queued_admission.rs` aborts the caller before commit rather than after commit and before response delivery. Add a deterministic post-commit/pre-response barrier, observe revision zero independently, disconnect, and verify unchanged keyed retry and conflict.
  - **F5 (REQ-005, REQ-006):** Add (a) held-ACK racing refusal of an existing PR reservation and (b) a capacity-sensitive concurrent producer test where duplicated attribution would exhaust capacity while first-consumer attribution fits.
