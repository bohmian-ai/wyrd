# Verification storage review

## Remaining tasks after TASK-007

**READY** for [009–014](tasks/TASK-001-hosted-restart.md#after-007)
under approved revision 2 (`352f9471b`). Claude Code Opus 5.6 at high
effort used `wyrd-task-review` on `e2f3aa6bb` and returned **REVISE_TASKS**.
F1 found that grouped dispatch could go unproved until activation. The
recheck returned **READY** on the revised tasks below. No findings remain
open. Both reviews were read-only and covered planning only.

- F1 closed. 009 now proves verdict changes on the selected store. The
  fourth execution's dispatch must refer to the third result even though
  that result sent nothing. 014 alone owns the two ordinary SDK refund
  journeys and the Python scheduled example. 013 proves delivery locally.
- A1–A3 resolved. The shared order explains why 009 lands first and names
  the shared queue fixtures. 010 and 012 isolate their browser deployments.

The reviewed task blobs for 001 and 009–014, respectively, were
`b927614aa`, `19e14e3ca`, `932cc97d2`, `780164e83`, `2c60af93c`,
`2b6910742` and `33df77c71`. Design `79490686d` is unchanged.

For 009 item 4 use the linked refund Service with `refund-hooks` and
control its group window. It judges the latest fact. The existing support
fixture judges all turns and cannot recover after a failure. Confirm the
selected store after restart in 010. Actual remote execution remains
part of 011's proof.

### Initial readiness review

On base `54e481ff5` under approved revision 2, independent
read-only `wyrd-task-review` returned **REVISE_TASKS** on the first pass.
The revised 011 requires a peer to distinguish the queued winner from
a private candidate before and after publication. The revised 013 checks
both delivery attempts while terminal publication is held. The reviewer
rechecked both, closed both findings and returned **PASS** for publishing
the planning changes with TASK-008 removed.

Reviewed design `79490686d`, shared order `94a89ed0a` and task blobs
009–014 in order were `04552e86a`, `4e8f533a9`, `780164e83`, `282ca2505`,
`2a91d7e43`, `a5abcec53`. Earlier references to 008 describe the
superseded plan. This review covers readiness only.

## TASK-007 remediation readiness

**READY** for [TASK-007-remediation](tasks/TASK-007-remediation.md)
under approved revision 2. Claude Code Opus 5.6 at high effort reviewed
the delivery sources and returned **FIX_REQUIRED** on task blob
`ef4a02a5d`. The corrected task `30814d9b1` addresses all five findings.
It preserves warm UID lookups across publication, forces a fresh cut on
fingerprint mismatch, assigns refusal auditing, separates peer v6 from
membership v1 and places successful local discovery in the registered
Postgres fixture.

The same model and effort rechecked the supplied revised task, authority
and source excerpts against the first review and returned **READY**.
The coordinator verified matching task blobs in both worktrees. This
verdict covers planning only. Keep F2 and F7 open for independent review
of the combined 007 candidate before merge and 008 activation.

## Revision 2 task readiness

**READY** for [TASK-007 F2](tasks/TASK-007-discovery.md#revision-for-f2--two-execution-sources-and-one-discovery-query)
and TASK-008. Independent read-only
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
007 measures server query costs. 008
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

- **Candidate:** `543a1a8ec` (code `986c9f3f6`, `1ce030efc`; repairs of `85531a504`, `7757a57b4`, `1ddeabe5d`, `56c9d06ac`, `a6c11c632`; base `4fa28d593`, `main` `024900da9`, approved rev 2 `b218797e9`)
- **Landed:** PR #326 at `54e481ff5` on `main`. The implementation matches `543a1a8ec`. Only the review record changed to include the final verdict.
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 6 — architecture, deletion scope, simplicity, and bounded F8–F10 repairs verified clean; zero structural or local findings)
- **Closed findings:** Round-1 F1 (scoped Drift pruning), Round-2 F3 (general diagnostic visibility rule + `RestrictedExec`), Round-2 F4 (Gate reservations), Round-2 F5 (prior acceptance evidence), Round-2/3 F6 (rustdoc `# Errors`), Round-4 F2 (SYSTEM principal + capture-time authority + deletion of tag 17), Round-4 F7 (receiver catalog cost model), Round-5 F8 (bound-tenant fragment refusal auditing + `FollowerResolutionError::Refused` separation), Round-5 F9 (capture-scoped failed schema resolution across concurrent/repeated fragments), Round-5 F10 (warm `0 + 0` SQL execution, exact returned IDs, corrupted-plan + decode/resolver counter ordering proof), and nonblocking `TASK-007-discovery.md` `@@CODE@@` cleanup.
- **Summary:** Two execution SQL names (`executions`, `execution_history`), four independent tenant-scoped logical `TableUid` grants, shared caller-authorized Verify & Open-in-Query selection, scoped Drift pruning, general diagnostic visibility rule (`RestrictedExec`), Gate reservations, capture-time listing authorization via `TailAdmission` (for remote and local listings, binding physical UIDs separately from logical grants and deriving SYSTEM solely from `PrincipalKind::System`), `PEER_PROTOCOL_VERSION = 6` vs membership `TAIL_PROTOCOL_VERSION = 1`, refusal precedence & sibling release, capture-scoped catalog resolution honoring the cold `1 + 0` / warm `0 + 0` / UID-only post-publication `0 + <=1` / invalid `0 + 0` / single forced refresh cost model, and deletion of pending tag-17 ticket authorization and superseded helpers verified clean. Serving-only inventory preserved for `TASK-008`.

## TASK-009

- **Candidate:** `2b5e00949` (repairs of `13315aac3`, `042a2b883`; base `9fcc5f70b`, `main` `9fcc5f70b`)
- **Landed:** PR #328 (`9d8a850b1f` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 3)
- **Closed findings:** F1 (directory/lifecycle/error-text charges, owning `Ends` struct, `runner/publication.rs` page halving), F2 (replaced `all()` with exact named history tests), F3 (rustdoc on `const SOURCES` in `groups/values/tests.rs:466`).
- **Summary:** Shared pinned group value resolution (`groups/values.rs`) for selected runner and execution details outside the scheduling lock with level-batched reads, nested source reuse, live memory accounting for directories/buffers/decoded copies/lifecycle error text through drain (`Ends`), deferral under unreadable sources or pressure before judgment, refund `on_verdict_change` 4-snapshot dispatch proof, REQ-015 StatementCapture & seeded pruning at 1 and 50 sources, plus the seven maintainer-authorized workflow guidance updates verified clean.

## TASK-013

- **Candidate:** `8d5549d0f` (base `9d8a850b1f`, `main` `9d8a850b1f`)
- **Landed:** PR #329 (`0d0c36c2ab` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 1)
- **Closed findings:** None (zero blocking findings).
- **Summary:** Proved scheduled failed-verdict Operator fan-out on the selected queue and private Bifrost tables while terminal lifecycle publication is held (`pg_operator_delivery::selected::failed_verdict_reaches_every_provider_before_it_is_published`), verifying independent failing and succeeding local receivers before publication, exact published result ID/verdict after release, no duplicate judgment/occurrence/dispatch on a later tick, and preserved ordinary Operator coverage (`failed_verdict_fans_out_to_every_provider_independently`). No production edits needed; `wyrd-testing/src/verification.rs::executions()` reads whichever queue the server uses.

## TASK-010

- **Candidate:** `861b36d0d` (repair of `68dfec516` / rebased `23a3b3e52`; base `0d0c36c2ab`, `main` `0d0c36c2ab`)
- **Landed:** PR #330 (`799107aa8c` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 2)
- **Closed findings:** F1 (EXPLAIN ANALYZE file pruning across >=5 seeded files matching 1 file), F2 (restored original `waiting == 1` check on ordinary Board deployment), F3 (completed occurrence `approval_id` compared to original `approval` in `decided_once`).
- **Summary:** Fixed nullable `authority` on refused queue rows in `wyrd-sql/publication.rs` (unblocking tenant publication when refused members exist) and `VerifySql::review_association` (reading frozen review rows directly without exposing refusals in discovery or disclosing to unauthorized readers outside the Repository), proved PR signoff restart & webhook redelivery (`pg_approvals.rs`) with selected-store confirmation before and after restart, proved both named Chromium `BoardReviews` cases on an isolated selected deployment leaving the ordinary Board server intact, and pinned refused-member lookup at `1 Bifrost / 0 PG` at 1 and 50 members with seeded file pruning. Pre-existing selected `pending` vs ordinary `waiting` discrepancy noted for TASK-014 activation.

## TASK-011

- **Candidate:** `60686ad17` (repairs of `6fc51b081` / rebased `9d1dfa766`, `037d54352`; replayed identically onto `799107aa8c` as `35f023750`)
- **Landed:** PR #331 (`5959d0f235` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 3)
- **Closed findings:** F1 (distributed join placement via `PublishedBoundary` + `planning_state` capping published subtrees at one task while preserving peer scans of joined tables, with broadcast & partitioned join regressions), F2 (`refusal()` immediately rejects first nonempty batch in `execution_grants.rs`), F3 (`build_node` `# Errors` rustdoc), F4 (`PublishedBoundary::task_count` `# Errors` rustdoc).
- **Summary:** Added worked administrator grant example in `design/sql-grants.md` (kept in packet until TASK-014), reusable `wyrd_testing::verification::ExecutionGrants` helper for TASK-012, fixed distributed Oracle placement (`PublishedBoundary` + `planning_state`) for grouped reads and authorized multi-task joins over published verification sources without changing wire/codec/catalog/role defaults, and proved real cross-pod peer execution (`execution_grants::output_grants_show_only_winners_across_pods`) over direct and queued writes with losing candidates hidden before/after publication, output-only filtering, authorized multi-task joins, foreign/physical UID refusals, and revocation.

## TASK-012

- **Candidate:** `982dd66b6` (repair of `a4bd27f2c`, plus maintainer `TESTING.md` doc commit `d5205d5a8`; base `5959d0f235`, `main` `5959d0f235`)
- **Landed:** PR #332 (`29fd06b93c` on `main`, verified exact patch match)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 2)
- **Closed findings:** F1 (captured Verify's `executed_params` and asserted submitted parameters and server-reported `executed.params` match on both Query runs), F2 (asserted absence of `input_digest`, `accepted_revision`, and `accepted_digest` across Verify's search response, both Query responses, and the downloaded CSV).
- **Summary:** Proved warm Verify facet/request budgets with Status and Verdict explicitly open together (overlapping search, summary, and one shared values request for both fields; closed facets search+summary only; zero warm session reads and single cold session read; 1-request paging/sorting/regrouping/uncached opening and 0-request closing/cached reopening) and the scoped Verify → Query → edited rerun → CSV download journey over HTTP-admitted, runtime-claimed/published executions (including held running executions before progress and a hidden sibling) on an isolated selected `BoardVerify` deployment reusing TASK-011's `ExecutionGrants` while leaving the shared ordinary Board server intact. Also includes maintainer's `TESTING.md` single-command handoff Clippy update.

## TASK-014

- **Candidate:** `370608dab` (repair of `ad11e871c`; base `29fd06b93c`, `main` `29fd06b93c`)
- **Reviewer:** Codex `gpt-6.3-astra` (`medium`, read-only)
- **Verdict:** `PASS` (Round 2)
- **Closed findings:** F1 (both exact approval selectors `an_agent_approves_a_pending_signoff` in MCP and `test_a_person_approves_the_pending_signoff` in Python on rebuilt extension passed), F2 (rustdoc added on both `LIMITED` items in `vala-verify/src/state.rs` and on `intake_batch_key_is_deterministic_and_distinct` with `# Panics` in `wyrd-server-outbox/src/scribe_outbox.rs`).
- **Summary:** Promoted `20261220100000_verification_progress.sql` into `wyrd-sql/migrations/` (`R100`), switched all remaining SQL callers/registrations/Gate/grants/outbox/scheduler/worker/publisher/Oracle/consumers onto `wyrd.verification_queue`, `bifrost.verification.executions`, and `bifrost.verification.execution_history`, deleted serving-only paths/isolated switches/superseded tables/grants/cumulative recovery/separate result retries, published `sql-grants.md` and saved-query guidance across docs/fixtures/examples/generated surfaces, resolved all eight activation fixes (including closing TASK-010's `waiting` vs `pending` Verify discrepancy), and ported `wyrd-vortex`'s canonical `239d01fe0e` cut-read single-flight fix (`74/74` catalog/flights tests + `3/3` 200-run concurrency runs). Verified `mise run test:sql`, focused journeys across Rust/MCP/Python/TS/examples/peer, single-command 23-package Clippy, `docs:check`, `codegen:check`, `check:deps`, `check:tenant-isolation`, `check:workspace-hack`, `lint:bifrost:file-lines`, `fmt:check`, and `git diff --check` clean. Remaining CI/integrated lanes explicitly documented in `TASK-014-activate-storage.md`.
