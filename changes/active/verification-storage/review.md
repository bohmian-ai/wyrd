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

- **Candidate:** `3973e64c9` (repairs of `10ad01888`, `a878e3c91`, `ebe1c570b`, `4e3aec8eb`, `197b2e971`, `246d29fa8`; base `913452c13`, `main` `e938319b4`)
- **Landed:** PR #323 (`3d29531e3` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 6)
- **Closed findings:** F1, F2, F3, F4, F5, F6, F7, F8, F9, F10.
- **Summary:** Direct two-slot reservation & nonblocking recording with delivery-loss accounting, dedicated live (`1 PG / 1 Bifrost / 2 waves`, streaming across >32 MiB physical duplicates/losers and incomplete history) and published (`0 PG / 1 Bifrost / 1 wave`) authorized reads hiding unprovable parents, exact publication custody, and Oracle 4-grant + independent `evidence`/`approvals` managed sources with governed pool accounting, `admission_at`/parent validation, public-only event projection, approved submitted activation fields, and `design/sql-grants.md` verified clean.

## TASK-005

- **Candidate:** `5fdf6b3e5` (repair of `a43f2b152`; base `c80412203`, `main` `3d29531e3`)
- **Landed:** PR #324 (`7ca2e2e59` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 2)
- **Closed findings:** F1, F2, F3.
- **Summary:** Cumulative group snapshot selection and `submit_history` activation under the existing scheduling lock (with pre-ACK/pre-commit/post-commit lost-response recovery, unpublished supplied input discovery within `0 PG / 1 Bifrost / 1 wave`, complete multi-frame input acknowledgement before group activity scheduling, visibility independent of scheduling ACK, repeated slots/cutoffs/result-ID ties, and atomic >5m `WYRD_VERIFICATION_409_SNAPSHOT_INCOMPLETE` refusal) verified clean.

## TASK-006

- **Candidate:** `5a182a605` (repair of `19575a1b0`; base `4a5feac04`, `main` `7ca2e2e59`)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `FIX_REQUIRED` (Round 2)
- **Closed findings:** F1, F2.
- **Open findings:**
  - **F3 (`AGENTS.md` test integrity):** `pg_github_delivery_history.rs:130-149,289,374,473,482` replaced `outcome()` (requiring `completed`) with `recorded()` (accepting any status), and retries on error code without checking HTTP 503. Restore the `completed` requirement at former `outcome()` call sites and require both HTTP 503 and `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` before retrying.
  - **F4 (`AGENTS.md` test integrity):** `pg_github_delivery_history.rs:460-491` dropped the Check `head_sha` assertion for head `b` on generation replacement. Restore it for stalled-create and held-Check cases, and account for the existing head `a` Check plus head `b` Check in the held-review case.
