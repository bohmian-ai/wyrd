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

## TASK-003

- **Revision:** `8966645de..b6939046f` (branch `task/verification-replay/TASK-003`)
- **Reviewer:** Codex `gpt-6.3-astra` (medium, read-only)
- **Verdict:** **PASS** (after R1 `FIX_REQUIRED` at `34f708009`, R2 `FIX_REQUIRED` at `09b6cbdd3`, R3 `FIX_REQUIRED` at `131585da9`, and R4 verification at `b6939046f`; merged in [PR #314](https://github.com/bohmian-ai/wyrd/pull/314) at `0a1da5de5`)
- **Closed findings:**
  1. **F1 — Live memory & pre-copy reservation (`REQ-009`):** Recovered values, live state, restored graph copies, and terminal-decision copies charged at decoded footprint (`footprint.rs`) until drop/drain; `RunState::restore_admitted` reserves memory before copying decoded input (`Busy` on intermediate pressure with zero copies); charges return to baseline across recovery, cancellation, terminal delivery, and drain.
  2. **F2 — Per-attempt enforced effect bounds (`REQ-008`):** Attempts strictly bounded across session turns, turn size, results, publications, tool calls, and per-producer evidence (`EvidenceReader::consumed_by`), including post-compaction provider calls; concurrent proof confirms one attempt cannot borrow another's evidence allowance or exceed bounds.
  3. **F3 — Closure reserve & post-terminal refusal (`REQ-005, REQ-007, REQ-008`):** Writer and reader both cap open/nonterminal histories at 33,488,896 bytes / 49,999 facts, permit the 65,536-byte / 1-fact reserve only for terminal closure, and reject revisions after terminal closure (`CandidateError::Closed`).
  4. **F4 — Plan admission feasibility (`REQ-002, REQ-008`):** Linear-pass admission counts unavoidable action/check starts, settlements, frozen fanout items, mandatory frame headers via `Extent::fact`, outcome-only evidence, and supplied item-field bindings matching evaluator semantics (`scope.rs`).
  5. **F5 — Static dispatch & hosted overhead (`REQ-001`):** Admission uses static generic dispatch with zero estimation on unlimited hosted/direct paths, and acquires history room before shared compute permits.
- **Notes carried forward to `verification-storage`:** Hosted scopes still declare no effect maximum and use the `consumed_by` default; both must be wired before hosted incremental activation. No production host activates incremental replay in this change.

## Integrated change review

- **Revision:** `0a1da5de5` (`origin/main`, PRs #312 `a0674798c`, #313 `8966645de`, #314 `0a1da5de5`), PR #315 (`65c4345fd`), and mixed-repeat summation remediation `65c4345fd..9db613f36` (branch `fix/verification-replay-mixed-repeat-sum`)
- **Reviewer:** Codex `gpt-6.3-astra` (medium, read-only)
- **Verdict:** Remediation **PASS** at `9db613f36` (`REQ-001`–`REQ-007` and `REQ-009` passed on `65c4345fd`; `REQ-008` mixed-repeat summation and Agent-check upper-bound filtering closed at `9db613f36`; final `$wyrd-change-review` on post-merge `origin/main` next)
- **Closed findings:**
  1. **F1 — Partial Agent budget, repeat summation & check upper bounds (`REQ-008`):** `account/plan.rs` preserves mandatory frozen fanout (including empty arrays and ordinary ordering dependencies), caps unavoidable Agent invocations at budget using cheapest-cost bounds, sums known per-member repeat counts across actions and item-filtered checks (with a 50,000-member evaluation cap), and shares item/input binding filtering across both lower and upper bounds without false 413 refusals.
  2. **F2 — Grouped recovery directory memory (`REQ-009`):** `vala-verify-history/src/reader.rs` reserves grouped directory memory before allocating `HistoryReader` (`HistoryError::Pressure` -> `Busy`) and returns a lazy consuming iterator from `finish()` holding the charge until drop with no second result directory.
