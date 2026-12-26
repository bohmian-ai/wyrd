# Verification replay review

## Task readiness

**READY** for the three [proposed tasks](tasks/TASK-001-selected-restart.md#delivery-order-and-shared-checks)
under [approved revision 1](spec.md), reviewed against `main` at
`4b4a2ad64` and the local initiative updates. Independent read-only review
confirmed the sequence, existing engine ownership and deferred hosted
activation. No blocking findings. TASK-002 includes the advisory to check
that cancellation or revocation suppresses late success.

This assessment covers the plan only. Delivery readiness and implementation
verdicts remain open.

## TASK-001

- **Revision:** `4b4a2ad64..2b0fd6c24` (code commit `aaf8b26d3`, branch `task/verification-replay/TASK-001`)
- **Reviewer:** Codex `gpt-6.3-astra` (medium, read-only)
- **Verdict:** **PASS** (after R1 `FIX_REQUIRED` at `f19d8ec56` and R2 repair verification at `2b0fd6c24`; merged in [PR #312](https://github.com/bohmian-ai/wyrd/pull/312) at `a0674798c`)
- **Closed findings:**
  1. **Interrupted reads (`REQ-001, REQ-005`):** Recovery and inspection share `read_history`; both refuse interrupted streams (including after the final frame), release buffers, and agree on completion.
  2. **Stale conditional selection (`REQ-004`):** Delayed selections reach the in-memory queue's conditional update after takeover and separately after unreclaimed lease expiry, verifying refusal, unchanged pointer, healthy-peer progress, and continuation from the winning predecessor.
  3. **Fault-matrix deadline & cancellation (`REQ-005`):** All six faults run on fresh admissions with positive remaining time, verifying recovery before expiry, timeout without dispatch after expiry, and cancellation during outstanding reads and deferrals.
  4. **Admitted identity (`REQ-003, REQ-006`):** Selected recovery checks runnable Verifier and subject references against verified admission before `RunState` construction, deferring mismatches as `execution_state_unavailable` while preserving hosted checkpoint compatibility.
- **Advisory carried forward:** Memory accounting in `vala-verify-history` (allocated capacity & peak live bytes) carries into TASK-003. Separate macOS UI rename commit `2d7f3abc6` retained.

## TASK-002

- **Revision:** `a0674798c..5f20a0d30` (branch `task/verification-replay/TASK-002`)
- **Reviewer:** Codex `gpt-6.3-astra` (medium, read-only)
- **Verdict:** **PASS** (after R1 `FIX_REQUIRED` at `d4b2eb2f4` and R2 repair verification at `5f20a0d30`; merged in [PR #313](https://github.com/bohmian-ai/wyrd/pull/313) at `8966645de`)
- **Closed findings:**
  1. **F1 — Interrupted remaining budget (`REQ-002, REQ-006`):** Both retry and no-retry interruption branches pin exact attempt numbers, provider requests, tool runs, historical spend, refusal reasons, and subsequent graph capacity.
  2. **F2 — Independent scheduling & publication fields (`REQ-002, REQ-006`):** Live-vs-selected comparisons cover nonempty settlement sources, discarded speculative dispositions with reasons, and distinct JSON/File receipts; restored citations exercise source lineage; ordered File receipts and cumulative byte-budget enforcement (78 refused, 77 accepted) verified across stored history.
  3. **F3 — Independent no-result expectation (`REQ-007`):** Expected failure captured from the dead worker's pre-discard in-memory state; inspection preserves the full original failure including `ended_at`, and settlement preserves status and sanitized error with zero judgment writes, calls, or selection advances.
