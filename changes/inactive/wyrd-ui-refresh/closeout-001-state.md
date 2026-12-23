# CLOSE-001 execution state

Task: [CLOSE-001](tasks/CLOSE-001-server-storage-foundations.md). Status: PASSED (maintainer, 2026-12-01; candidate `close001/r1` at e3563a285).
Authority is the task and its linked design owners only. Evidence is recorded in
the task's scenario sections; this file tracks execution mechanics and progress.

## Mechanics

- Base: `change/wyrd-ui-refresh` at `b857207b5`. Design docs are uncommitted in the
  main worktree and are read there by absolute path.
- Workers run in separate worktrees on `close001/<stream>` branches and may make
  local commits there. Results are merged into `close001/integration`
  (`../wyrd-ui-refresh-CLOSE-001`); the final diff is applied to
  `change/wyrd-ui-refresh` uncommitted. Committing that branch is maintainer-owned.
- Worker briefs contain only: owned scenario numbers (read verbatim from the task),
  the design owners those scenarios link, repository rules and the
  `$wyrd-implement` skill. No orchestrator-added behavior, phasing or signatures.
- The orchestrator may decide worker questions, but only after reading the
  relevant approved design owners and task text. Every decision cites the exact
  design passage (file and section) it rests on and is logged below. Reversible
  repository-local details go back to the worker to decide and record. Only a
  conflict between approved readings goes to the maintainer, quoted.
- Diagnosticians: read-only `codex exec`, given only command, trace and diff.
- Source PR worktree `../wyrd-ui-refresh-UIPERF-PR-REVIEWS` is read-only input.

## Streams

| Stream | Task scenarios | Worktree / branch | Status |
|---|---|---|---|
| pr-oracle | 10, 11 | `-CLOSE-001-pr-oracle` / `close001/pr-oracle` | 17b5ddf60 merged into integration (b057fb754). Reviewed: superseded-generation gap allowed by disposition.md ("Missing metadata does not block verification or imply that no execution ran"); FIND-8 recovery excluded per task. CLOSE-002 dep: UI observe.ts loadReviewSets still reads removed fields |
| contracts | 1 | `-CLOSE-001-contracts` / `close001/contracts` | 5af0c65b0 merged into integration (ff) |
| storage | 6; 9 (File/Card deletion) | `-CLOSE-001-storage` / `close001/storage` | 4b63b835a IMPLEMENTED. Reviewed: outbox-full 503 matches storage-recording.md "Approved saturation behavior"; storage:delete explicit-only per decision 5. merged into integration (a4f3dac65) by the integrate stream |
| integrate | storage merge + obligations | integration worktree | done: a4f3dac65, 1548060a9, cbef66aa6. S6-dependent usage assertions restored to original position and passing; Card-deletion-after-replay assertion restored and passing; unused definer dropped by migration 20261130230000; pg_verification_routes x2 fixed (test helper ignores read-time `review`) |
| usage | 7, 8 | `-CLOSE-001-usage` / `close001/usage` | b74ca0c88 merged into integration (7d8a363b6); BLOCKED parts listed under Integration obligations |
| gateway | 5 | `-CLOSE-001-contracts` / `close001/gateway` (from integration at 5af0c65b0) | a3539fc52 merged into integration (f2014b479). Reviewed against task S5 and tenant-policy.md "Approved shared primitives and Gateway changes". New migration re-keys gateway spend by target. Operator-source Gateway budgets belong to S2 |
| policy | 2, 3; 9 (retention); S1 deps | `-CLOSE-001-policy` / `close001/policy` | 4f3e06977, 157609019, 04254d2ad merged into integration (a5a3d6561, clean). Open items handed to policy-finish |
| policy-finish | S3 production measurement via Usage aggregates; S2 tenant-retention write atomicity check; S3 late-fill fencing proof; docs:check | `-CLOSE-001-policy` / `close001/policy-finish` (from a5a3d6561) | e3077e0c6, 043c63f41 IMPLEMENTED: measurement via UsageReports::measure; storage budget uses standalone_bytes (resource-accounting.md StorageCapacityBudget); retention writes one tenant transaction; fencing test; docs:check green. Sent back: per-tenant publish violates tenant-policy-flow.md approved batch ceilings ("bulk-upsert successful snapshots in bounded transactions") → ff5474ee7 bulk publish done. Sent back again: worker claimed 256 with 8 slots, violating "Claim only when an execution slot is available" (approved scheduler sweep; attempt/lease limits) → f4a0fe676 claims ≤ free slots. Fast-forwarded into integration (f4a0fe676) |
| admission | 4 | `-CLOSE-001-usage` / `close001/admission` (from a5a3d6561) | 298d8005a IMPLEMENTED. Reviewed: put_file exemption OK (only caller is admitted verification output; flow inventory "admitted verification outputs … must finish"); local upload URL = existing authorization OK. Sent back: merge integration f4a0fe676; add runtime proof for Gateway batch new-vs-retrieve/cancel, capture, and operator-source Reject at an entry owner (task S4 "Source-based call-path inspection complements, not replaces") → 6853d05b5, 9c4435ec7; fast-forwarded into integration (9c4435ec7) |
| estimate | 8 (estimate part) | `-CLOSE-001-usage` / `close001/estimate` | ad9efe12c IMPLEMENTED, fast-forwarded into integration. Reviewed against usage overview "Exact response extensions" (UsageEstimate). Pricing lookup folded into the SYSTEM-principal SELECT to keep the approved 3-SELECT budget; overview's read table does not list a pricing read: flagged to the maintainer as a design-table note |
| final verification | all | integration (ad9efe12c) | BLOCKED: S2, S11 PASS; S1, S3–S10 FAIL (proof gaps + 2 production defects). Evidence recorded in the task's scenario sections and "Final verification evidence". Fixes F1–F4 are uncommitted in the integration worktree |
| remediation (round 1) | all FAIL items from final verification | integration at c19c9ec3e (final-verification fixes committed there) | merged into integration at aa3d20f1e. Maintainer: the implementation is rejected until it aligns with CLOSE-001. Workers: r-s4 (S4; `-usage` / `close001/r-s4`), r-s5 (S5 + F1; `-contracts` / `close001/r-s5`), r-policy (S1, S3; `-policy` / `close001/r-policy`), r-storage (S6, S9 + F4; `-storage` / `close001/r-storage`), r-usage (S7, S8; `-usage-r` / `close001/r-usage`), r-s10 (S10; `-pr-oracle` / `close001/r-s10`). Briefs point only at each scenario's recorded open items; workers return evidence for the orchestrator to record |
| task review r1 | all | integration (aa3d20f1e), base b857207b5 | FAIL (FIX_REQUIRED): S11 PASS; FIND-CLOSE-001-1..6. Remediation task `review/CLOSE-001-r1/CLOSE-001-R1-foundation-corrections.md` (proposed, awaiting maintainer assignment). Codex `$wyrd-task-review`, reports in `review/CLOSE-001-r1/`. The round-2 self-check run (verify2) was stopped by the maintainer; all verification goes through task review |

| remediation r1 | FIND-CLOSE-001-1..6 | `-CLOSE-001-contracts` / `close001/r1` (from aa3d20f1e) | BLOCKED on ui:check only (maintainer: the `VerificationExecution.svelte:358` `generation` error is CLOSE-002). Commits: b83821758 (FIND-5), 28836a152 + 8539a11e8 (FIND-4), 223bbcd48 + 7fc48df67 (FIND-1), 6764cfa14 (FIND-2), 811761a0a (FIND-3). FIND-6: 199 changed Rust tests and the SDK journeys pass; other gates green. Evidence is in the remediation task's closure table. Awaiting a maintainer-initiated `$wyrd-task-review` |
| remediation r2 | FIND-CLOSE-001-1, -6 | `-CLOSE-001-contracts` / `close001/r1` (from 8539a11e8) | IMPLEMENTED. e3563a285: Gateway section writes advance the policy revision (FIND-1). FIND-6 Path B: maintainer waiver for CLOSE-002-owned `generation`/`members` consumers; pnpm test 196/196, host svelte-check only waived errors, CLOSE-001 Gateway UI integration test passes. Evidence in `review/CLOSE-001-r2/` task. Awaiting a maintainer-initiated `$wyrd-task-review` |

- r-storage: ACCEPTED at 6b92a8ade (F4: the shed test seeds its neighbor tenant before constraining the outbox; the shared fixture is unchanged; the builtins order is kept) and 1897cbb0f (S6/S9 proofs). Two items were sent back once: the recorded_at retry proof and the F4 fix site.
- r-s4: IMPLEMENTED at 13079bc43. Held for a MAINTAINER decision: is the ObjectStorage check placed at each new File publication (A, the worker's choice; tenant-policy-flow.md:416 "internal put_file entry points") or at verification admission (B; flow inventory row "admitted verification outputs … must finish", :419)?
- r-s5: ACCEPTED at 050ebeeba.
  - S5 ledger defect fixed per decision 12 (pre-fix failure observed); wyrd-design.md Gateway budget paragraph gains the rule.
  - New tests cover UnknownCostPolicy independence and all nine subject × target combinations.
  - F1 diagnosed (Codex): per-replica pool exhaustion was fixed by giving each test replica its own pools via `fresh_runtime_handles`; lane_wait was a cold policy read in a test meant to exercise the warm path, so the test now warms first.
  - Server lib selector 149/149.
- r-s10: ACCEPTED at 5f69b5f3b.
  - Production defect: PR history rows shared their execution's outbox lane, so a held history write stalled the verification.
  - Fixed with a dedicated fifth lane in the existing outbox, per schema.md ("records through the existing asynchronous outbox. No verifier-pipeline stage waits for PR metadata recording"). Pre-fix failure observed.
  - wyrd-design.md and bifrost-design.md updated.
  - The lane-count change touches every outbox write, so final verification must run the broader Scribe/outbox lanes.
- r-usage: ACCEPTED at 50936ae1c. All S7/S8 open items are asserted.
  - `UsageReports` is made pub with a test-only `explain_ingress`, following the inventory `explain_storage` pattern.
  - The pricing-in-SYSTEM-SELECT note is still flagged to the maintainer.
- r-policy: ACCEPTED at 83c7ad335.
  - S1/S3 open items are covered by runtime tests only; no production change. TS codegen roots were added.
  - Recorded limitation: the 1 s pull and 60 s reconcile cadences are shown by their constants and the pull-batch test.
- Integration: r-s5, r-storage, r-s10, r-usage and r-policy are merged into close001/integration at 971224574.
  - managed_rewrite.rs conflict resolved by keeping both assertion sets.
  - r-s4 merged at aa3d20f1e (decision 13). Round-2 self-check launched on aa3d20f1e, then stopped by the maintainer; verification moved to Codex `$wyrd-task-review` (review/CLOSE-001-r1).
- Unowned, for task review: the r02 `pg_github_pull_requests` "too many clients" failure.

## Log

- 2026-11-30 restart 1 (discarded): orchestrator briefs and answers added rules
  outside the approved design; maintainer stopped all workers. All partial edits
  were discarded and branches reset to `b857207b5`. Nothing from that run is used.
  The "open questions" raised then were not open: each is settled by the design
  or is a reversible implementer detail.
- 2026-11-30 restart 2: four streams launched with task/design-only briefs.
- 2026-11-30 contracts (S1) merged; wave 2 launched: gateway (S5) and policy
  (S2, S3, S9 retention, S1 deps) with the same brief template plus a pointer
  to the decisions below.

## Orchestrator decisions (each cites its design basis)

1. S1 administration path = existing section owners keep their writers; no whole-document route.
   - Gateway governance: closeout-001-sql/gateway/controls.md ("SELECT governance, fallback, capture FROM wyrd.gateway_policies"; "Configuration section saves remain existing actions").
   - Retention: closeout-001-resource-accounting.md TableRetentionRule ("existing retention API/owner, not a second independently mutable expiration configuration"); spec REQ-031.
   - New writers only for: resources budgets/default retention/member_limit, the UsagePricing document, and the operator source (tenant-policy.md: "operator-only write authority").
   - All sources advance one effective revision (tenant-policy.md, operator/tenant composition).
   - Route paths/permission names are not named by the design. The worker follows the existing conventions in wyrd-design.md and wyrd-security-posture.md, prefers existing permissions, records the choice and updates the authority. FLAGGED to the maintainer.
2. Sequencing: S1 admin path/journey and member_limit enforcement are implemented with S2 persistence (later policy stream); contracts worker reports them as dependencies, no stubs.
3. GatewayBudget `target`/`on_exhaustion` added as contract (tenant-policy.md "Approved shared primitives and Gateway changes"); enforcement is S5.
4. Usage: `estimate` waits on S1/S2 contracts (no stub). Standalone origins = Card/Artifact/File/RumSource/GatewayCapture; BifrostData/BifrostMetadata not standalone (storage-recording.md "Approved Bifrost origins", "Approved standalone origins").
5. S9 File deletion authority: the admin wildcard does NOT imply `storage:delete`; only an explicit grant authorizes (storage worker's Reading B).
   - Basis: tenant-policy.md "Completed-File deletion contract" ("dedicated `storage:delete` grant explicitly assigned"); storage-recording.md "Completed standalone File deletion"; notes.md; spec ("explicitly assigned admin storage:delete grant"); resource-accounting.md Retention ("deletion permission enabled").
   - Mechanism: reuse the existing explicit-grant rule in wyrd-security-posture.md Permission model ("Broad grants never erase required explicit grants").
6. Storage provisional flags (usage worker's Reading A):
   - Rule: `UsageStoragePeriod.provisional = measured_through < to`; `UsageStorage.provisional = true`.
   - Basis: the existing UsageReport.provisional meaning ("may still grow as late deltas land"); tenant-policy-flow.md ("storage measurements lag … neither … bounds total lag"); storage-recording.md "Batching and failures"; resource-accounting.md ("Historical uncertainty must not be silently treated as exact").
   - No backlog signal (storage-recording.md: no new queue/journal).
7. One `UsageStorage` definition, owned in wyrd-spec usage.rs (usage overview "Exact response extensions"); the snapshot reuses it.
8. Contracts review: an invented 255-byte/control-character table-name rule was removed in favor of the existing owner `TableRef::parse_fqn` at the server write path (S2). Basis: resource-accounting.md TableRetentionRule ("validated by the existing table-name owner"); tenant-policy.md Approved bounds.
9. UsagePricing is operator-written (platform tenants route); tenant admins do not write it.
   - Basis: tenant-policy.md intro ("Enterprise supplies commercial terms through OSS contracts"); resource-accounting.md UsagePricing ("operators/enterprise supply values").
10. RESOLVED by the maintainer (2026-11-30): ceiling (reading B); recorded in resource-accounting.md "Approved versioned resource shape". Originally escalated: is operator-source retention (default_retention / retention[]) a floor or a ceiling for tenant rules?
   - resource-accounting.md: "tenant choices cannot relax operator rules".
   - The composition rules in tenant-policy.md and tenant-policy-flow.md define this only for budgets (Reject) and member_limit.
   - Interim refusal superseded; the policy worker implements the ceiling.

11. Gateway capture inventory is per physical write: reusing identical bytes that are already stored records no fact.
   - Basis: storage-recording.md "Outcome" ("Gateway … do not append their own inventory facts"); "Recorded effects" (put/create → completed object; capture writes use the recorded backend, not separate emitters; physical accounting by backend/storage_path).
   - The per-call sentence in architecture/bifrost-design.md is drift and is corrected in its owner.
   - The `:4991` test asserts one physical object (same backend/storage_path), not a row count.

12. Unpriced attempts under a report-only Gateway budget (r-s5 reading A):
   - The budget's spend counts only known cost. An unpriced attempt adds nothing and keeps its cost unknown on its records and in the separate monthly unpriced count.
   - Rejecting budgets keep their conservative reservation charge.
   - Basis: tenant-policy.md "Approved shared primitives and Gateway changes" ("Unknown cost stays unknown"; "No per-call database row … or new distributed quota coordinator"); controls.md ("never come from the monthly unpriced count"; "the separate unpriced count protects unknown-cost visibility. No new … accounting pipeline").
   - Reading B (a persisted unknown marker, nullable `consumed`) is not approved.

13. S4 internal File output: MAINTAINER chose A (2026-12-01).
   - ObjectStorage is checked at each new File publication (`Publications::path`, before `put_file`); replays and JSON publications are not refused.
   - Basis: tenant-policy-flow.md:416 ("internal put_file entry points"). The flow-inventory "admitted verification outputs … must finish" covers already-admitted Files and their async inventory.

## Final verification findings (ad9efe12c)

Four Gateway lib failures:
- `:2074` (warm budgets issue SQL) and `:7811` (one audit decision instead of two). Same cause: the fixture never started the tenant-policy worker, so policy cache fills were never kept.
  - Fix: the fixture starts the real worker and warms each tenant through a watch-based listener wait, following the GatewaySnapshots pattern. An earlier sleep-poll version was rejected.
- Shed-status test: tenant bootstrap had an inventory dependency cycle.
  - Fix: `BuiltinTables::ensure_tenant` ensures storage.objects first. This rests on storage-recording.md "Approved saturation behavior" and the storage.objects self-exclusion.
- `:4991` capture row count: see decision 11.

Re-run outcome:
- F2 (rustdoc) and F3 (capture per physical write; bifrost-design.md sentence corrected): done.
- F1 fixed budgets_charge. lane_wait still fails, and three tests that previously passed now fail with "gateway administration storage is unavailable". No traced diagnosis yet.
- F4: the shed test still fails 3/3. The test fills the outbox on purpose before seeding a second tenant, and refusing at that point is the approved behaviour. Whether the builtins reorder is needed at all is undiagnosed.

Production defects found:
- S4: no new internal File write is ever admitted against ObjectStorage, because verification admission checks only BifrostIngress. This contradicts tenant-policy-flow.md row "Internal File output … Covers internal writes". The orchestrator's earlier acceptance of the put_file exemption missed that no admission point covers ObjectStorage.
- S5: `ledger.rs:383-386`/`:557` settles an unpriced attempt under a report-only budget as known 0, contradicting the task's "An unpriced cost remains unknown".

Nothing is applied to change/wyrd-ui-refresh.

## Integration obligations (open)

- Mechanical deviation, recorded: approved storage-time SQL wraps bind placeholders in `arrow_cast` because Oracle binds them as text.
- CLOSE-002: UI `observe.ts loadReviewSets` reads removed PR fields. CLOSE-003: UI settings still reference `object_content`; Gateway settings UI.
- Final verification on integration after policy-finish and admission merge: focused tests per scenario, codegen:check, check:tenant-isolation, check:deps, fmt, lints, docs:check, git diff --check; then record evidence in the task's scenario sections and apply the diff uncommitted to change/wyrd-ui-refresh.
- Card-wide deletion row kept beside per-object deletions: allowed by storage-recording.md ("Delete accounting is per physical object rather than only a synthetic Card-wide tombstone; keep existing Card deletion/replay semantics where they protect the domain lifecycle"). Resolved.
