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

- **Candidate:** `2becf32d1` (base `e973f851e`, `main` `efd727694`)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `FIX_REQUIRED`
- **Open findings:**
  - **F1 (REQ-008, REQ-015):** Lost grouped selection reply triggers an individual conditional write in `GroupCommit::progress()` before Vala reconciles; return uncertainty for grouped observation first and capture all selection + observation SQL statements.
  - **F2 (REQ-001, REQ-005):** Ordinary submission changed validation/reservation order (`VerificationInputTooLarge` vs `VerificationStagingFull`); isolated refused target falls through to `submit_recorded()` without `admission_at`. Restore ordinary order and add explicit isolated no-input refusal path.
  - **F3 (REQ-001):** Single-implementation forwarding trait `HostedRun` (`Arc<dyn HostedRun>`) violates the trait ownership rule; keep concrete `RunState` static dispatch.
  - **F4 (REQ-007, REQ-008):** Assert actual tool executions (`fs.write`, `publish`), returned approval receipt identities, and remaining budget consumption; prove the real bounded approval recheck repairs a racing approval without manually updating `next_attempt_at`.
  - **F5 (REQ-015):** Add seeded PostgreSQL EXPLAIN plan for the prospective claim statement and observable partition/file pruning evidence for the Bifrost history read, plus F1 wait accounting.
  - **F6 (`wyrd-sql/AGENTS.md`):** Remove `&PgPool` from `inventory()` in `pg_verification_progress.rs`; accept the fixture instead.
