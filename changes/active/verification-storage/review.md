# Verification storage review

## Revision 2 task readiness

**READY** for [TASK-007 F2](tasks/TASK-007-discovery.md#revision-for-f2--two-execution-sources-and-one-discovery-query)
and [TASK-008](tasks/TASK-008-activate-storage.md). Independent read-only
`wyrd-task-review` found no open planning blockers. Reviewed draft spec
`705773b0e`, delivery task blobs `619946b6d` and `8fe1a3657` at
`3cb740f31`, cross-checked against `main` at `024900da9` with 007
blob `b605ab2d6`. The delivery copy preserves its execution record.

Clarified task revision pins, reuse of stream revocation evidence and
saved-query guidance. The reviewer reconfirmed READY on delivery blobs
`632c0bbe6` (001), `9561a7c6a` (007) and `bb7fafbfa` (008), with
no open findings. 007 owns isolated proof. 008 owns activation,
peer execution, Chromium and shipped journeys. The maintainer approved
[revision 2](spec.md#readers-and-downstream-work) for 007 and 008.
F2 remains open for implementation and independent repair review.

## Revision 1 task readiness

**READY** for the [eight proposed tasks](tasks/TASK-001-hosted-restart.md#delivery-order-and-shared-evidence)
under the then-approved revision 1. Independent read-only review against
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

- **Candidate:** `338bce044` (repairs of `19575a1b0`, `5a182a605`; base `4a5feac04`, `main` `7ca2e2e59`)
- **Landed:** PR #325 (`024900da9` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 3)
- **Closed findings:** F1, F2, F3, F4.
- **Summary:** Independent private `github_delivery` / `github_delivery_cancelled` outcomes in `execution_history` (leaving `accepted_revision` / `accepted_digest` unchanged), selective missing-delivery recovery on restart, first-outcome immutability & extraction reuse across re-park and receipt expiry, pre-mutation PR generation and access revalidation after each GitHub lookup, reservation identity without input, and REQ-015 `1 PG / 1 Bifrost / 2 waves` live-detail check at 1 and 50 outcomes verified clean.

## TASK-007

- **Candidate:** `7757a57b4` (repairs of `85531a504`; base `4fa28d593`, `main` `024900da9`, approved rev 2 `b218797e9`)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `FIX_REQUIRED` (Round 2)
- **Closed findings:** Round-1 F1 (scoped Drift predecessor pruning verified in `sources.rs` and `published.rs`).
- **Open findings (Round 2):**
  - **F2 (High, REQ-011 — peer authorization binding incomplete):** `planner.rs:1291-1294`, `plan_and_helpers.rs:1388-1454`, `oracle_impl.rs:649-664`, `peer_service.rs:425-451`. The permission digest includes only coarse operation + contributing logical table identities, omitting managed parent scope, authorization revision, and effective ceilings; the live peer only validates non-empty digest and assignment identity. Bind the complete effective authorization boundary into the trusted distributed query context and validate it before peer source access; add focused digest tests varying parent scope, authorization revision, and ceilings with constant SQL and logical grants.
  - **F3 (High, REQ-011 — execution diagnostics disclose pre-authorization scan activity):** `sources.rs:361-372,635-659,835-837`, `plan_and_helpers.rs:775-800,818-836`, `profile/document.rs:329-360,435-498`. Published provider exposes underlying physical scans as execution-plan children whose metrics appear in `EXPLAIN ANALYZE` and recorded profiles, letting a scoped caller distinguish a hidden execution from an absent one. Prevent caller-visible explanations and profiles from exposing unauthorized intermediate execution activity; keep internal pruning probes via authorized test instrumentation; add a negative case comparing a hidden execution with an absent execution through both diagnostic surfaces.
  - **F4 (High, REQ-003, REQ-011 — Gate does not reserve `executions` and `execution_history`):** `gate/mod.rs:1213-1247,1261-1272,1308-1316,1332-1349`, `gate/tests.rs:1392-1432`, `tables/mod.rs:1336-1354`. Gate's server-owned verification table list still names only the four superseded tables, letting broad record writers or SYSTEM pass Gate for `executions` and `execution_history`. Reserve both execution tables at the Gate owner, preserve ordinary-install reservations until `TASK-008`, update the serving-only inventory, and extend the Gate refusal matrix (including wildcard admin and SYSTEM) to prove rejection before Scribe.
  - **F5 (Medium, Acceptance 3–4 — overstated acceptance assertions & weak retired-name error checks):** `published.rs:924-944,1038-1052`, `visibility.rs:147-162,275-296`, `sources/tests.rs:1157-1214`, `TASK-007-discovery.md:311-315,348-355`. Exercise an unrestricted output-only `SELECT *` query (no `execution_id` predicate) at the server boundary, assert specific expected refusal codes for retired names, test actual permission-digest construction (with F2), and either invoke real CSV export verification or accurately state the remaining browser-dependent assertion in `TASK-007-discovery.md`.
  - **F6 (Low, AGENTS.md rustdoc):** Add `# Errors` rustdoc to `QueryPage::run` (`published.rs:924-933`), `Site::counted` (`visibility.rs:147-157`), and audit any other new/changed fallible Rust items on this branch.
