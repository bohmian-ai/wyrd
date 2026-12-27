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

- **Candidate:** `d82bd7d3f` (repairs of `c5c7fce32`, `1e25841ce`; base `90c2037f8`, `main` `fb7306cef`)
- **Landed:** PR #322 (`e938319b4` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 3)
- **Closed findings:** F1, F2, F3, F4.
- **Summary:** Token-fenced settlement with compute release, takeover/cancellation/revocation Scribe-outage races, lost-settlement-reply retry idempotency, committed lifecycle-version trigger & immutable `admission_at` enforcement, partial-page outbox publication within minimum reservable capacity, version-fenced grouped publication clears, out-of-order replay & conflicting terminal identity rejection, and REQ-015 StatementCapture (with known-lookup positive controls) + seeded EXPLAIN verified clean.

## TASK-004

- **Candidate:** `10ad01888` (base `913452c13`, `main` `e938319b4`)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `FIX_REQUIRED` (Round 1)
- **Open findings:**
  - **F1 (REQ-011):** `Published::events` (`sources.rs:950-969`) serializes full `ExecutionState`, exposing private `AcceptedPublication.objects` descriptors to public SQL readers. Project only authorized progress metadata and test a File publication asserting private descriptors stay hidden.
  - **F2 (REQ-011):** `plan_and_helpers.rs:1072-1076,1115-1118` bypasses independent `evidence` and `approvals` table grants via `parent_reader` shortcut. Enforce independent grants on the isolated path (preserving ordinary servers until 008), update `design/sql-grants.md`, and extend `each_source_needs_its_own_table_grant`.
  - **F3 (REQ-003, REQ-007, REQ-010–011):** Oracle history scan omits `admission_at` (allowing cross-bucket frame substitution) and lifecycle grouping ignores retained parent identity (allowing conflicting parents to collapse). Validate physical `admission_at` and reject conflicting retained parents with controlled source tests.
  - **F4 (REQ-011):** Missing or malformed published parent identity returns corruption/internal errors instead of being indistinguishable from unknown execution (even for admins). Hide unprovable parents as not-found while retaining internal diagnostics, and test missing/malformed parents including admin access.
  - **F5 (REQ-015):** Published terminal detail runs a queue lookup (`1 PG / 1 Bifrost / 2 waves`) instead of meeting the `0 PG / 1 Bifrost / 1 wave` ceiling. Satisfy `0 PG / 1 Bifrost / 1 wave` for published terminal detail while keeping `1 PG / 1 Bifrost / 2 waves` for live reads, and update the 1-vs-50 StatementCapture test with a known-lookup positive control.
  - **F6 (REQ-015):** Oracle managed sources (`sources.rs`) use `ByteLedger::new(u64::MAX)` and allocate/stage unbounded lifecycle/history batches before charging the governed query memory pool. Account for retained & transient working memory through the governed pool, bound staging, prune where valid restrictions exist, and add a source-level memory refusal/release test + seeded plan check.
  - **F7 (REQ-003, REQ-012):** Submitted `activation` projection (`sources.rs:888-904`) drops idempotency key, request digest, and accepted authority. Preserve approved activation fields and add a keyed-submission projection assertion.
  - **F8 (`AGENTS.md` rustdoc):** Add `///` rustdoc to undocumented methods (`schema`, `table_type`, `name`, `properties`, `children`, `required_input_distribution`, `required_input_ordering`) in `sources.rs` and local test constants in `scribe_outbox.rs` / `pg_direct_execution.rs`.
