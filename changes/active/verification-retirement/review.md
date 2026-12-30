# Verification retirement review

## Task readiness

**READY** for [TASK-001 through TASK-008](tasks/TASK-001-independent-delivery.md#delivery-order-and-shared-evidence)
under [approved revision 1](spec.md). The independent `wyrd-task-review`
reviewer rechecked all eight revised tasks for ownership, removals,
preserved behavior and the cheapest sufficient evidence for each
acceptance entry. The recheck returned `READY`. No planning findings
remain open.

- **Shared completion, closed.** 001 proves the common decision for new
  completions, replays and stale attempts. 004 and 005 consume it. 007
  checks the same operation on the ordinary serving path.
- **First sweep, closed.** 008 compares the same pending deliveries,
  active jobs and producer decisions before restart, after restart and
  after the first production sweep. It checks actual removal in a quiet
  tenant and compares reported counts and ages with fixture expectations.
- **Authorization, closed.** 001 tests delivery and revocation after
  removal and restart before expiry. 005 checks lost access on replay
  of an existing review key separately from permission to deliver.
- **Admission, closed.** 002 verifies reservation before staging. 003
  and 008 use independent replicas across restart and expiry with delayed
  and concurrent cleanup. 007 checks rollback of mixed admissions and
  completions in the same fixture.

Reviewed working tree based on `29fd06b93c77`. The SHA-256 of the eight
task files concatenated in task order was
`414e64b8ac0c3ce349ac5632eb4af6270f5aebb277f713f05a49df4c1272e0b0`.
This review covers planning only. Implementation, tests and integrated
acceptance are pending.

[Stage 3](../../completed/2026/verification-storage.md) has since landed. The task digest
above predates the storage reference updates in 001 and 006. The task
requirements and dependencies are unchanged.

## Packet publication

**PASS** for the independent review of `367c330db8..a2a05eb291`. No open
findings. The rebase preserved the approved patch. The design, specification,
eight tasks, roadmap and architecture agree on retry expiry and deletion
safeguards. Relative links and `git diff --check` passed. This verdict
covers publication only.

## TASK-001 — Deliver a scheduled failure after removing its job

- **Round 1 (`67e17bdf2..2750d66ae`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only).
  1. **Installed-schema completion can report multiple winners** (REQ-002, Acceptance 1): closed in Round 2 (`8688d69da`).
  2. **Changed completion reads lack required cost evidence** (REQ-012, Acceptance 1, `AGENTS.md`): closed in Round 2 (`8688d69da`).
  3. **Applicable isolation and dependency gates missing from record** (TASK-001 shared proof, `TESTING.md`): closed in Round 2 (`fb019ca4b`).
- **Round 2 (`67e17bdf2..fb019ca4b`):** **PASS** (Astra 6.3 medium, read-only). All three Round 1 blockers closed; `git diff --check` passed. Advisory follow-ups retained for TASK-002..TASK-007 (remove remaining producer orchestration in `complete_many` and fixture-selected SQL at cutover).
- **Integrated:** PR #340 squash-merged to `main` at `d511c2c45` (verified identical to reviewed `5ebf8f047`).

## TASK-002 — Submit one scheduled job and replay its original window

- **Round 1 (`d511c2c45..173742f4b`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only).
  1. **Published replay loses accountable subject** (REQ-001, REQ-005, security posture): `resolve_replayed` / `PriorOccurrences::published` builds a SYSTEM query context without attaching the served subject (and multi-owner batches cannot reuse only the first admission's subject). Preserve narrow SYSTEM actor with accountable served subject/delegation attribution while keeping the read ceiling.
  2. **Published replay recovery observable only via logging/test-support** (REQ-005, design notes): `resolve_replayed` logs and discards the recovered ID (`()`), exposing it only in a test-support vector. Deliver the recovered original execution ID at the producer boundary while preserving asynchronous admission.
  3. **Incomplete changed-read cost proof** (REQ-012): add prospective binding-identity `StatementCapture` at both 1 and 50 items, large-seeded Bifrost plan/pruning evidence for `prior.rs:131–166`, and fresh-admission Bifrost capture not restricted solely to prior-lookup spans.
  4. **Missing execution evidence** (TASK-002, shared proof): record tested revision, focused SQL integration, journey, Clippy, formatting, `check:tenant-isolation`, `check:deps`, and `git diff --check` results (including after the `scheduled.rs` split and wait accounting for the background admission lane).
  - Advisory (non-blocking): note positional mapping of duplicate requested occurrences in `prior.rs:143–160`, record background-lane Bifrost wait in evidence, and keep positive identity/count check in `pg_verification_groups/selected.rs:439–455`.
- **Round 2 (`d511c2c45..79bca875d`, delta `173742f4b..79bca875d`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only). Round 1 findings 1 & 2 closed; two blockers remain:
  1. **Mixed-owner replay exceeds the approved Bifrost statement ceiling** (REQ-012): `prior.rs:69–97` partitions a batch by accepted authority and runs one Bifrost statement per owner (`admission.rs:669` expects 2 statements for 2 owners, scaling to 50 for 50 owners), violating the 1-Bifrost-statement ceiling at 1 and 50 items. Preserve accountable attribution and satisfy the approved ceiling (or escalate for spec revision if per-authority budget were unavoidable).
  2. **Replay wait accounting understates affected admission paths** (REQ-012): `SubmissionSink` awaits published recovery inside the shared outbox writer slot (`submissions.rs:424`, `outbox.rs:1165`), blocking lane 0 (shared with manual submissions) and occupying up to all 4 shared writer slots across tenants. Fix the blocking/ownership or wait accounting so admission behavior stays within approved requirements.
- **Round 3 (`d511c2c45..1e2853a69`, delta `79bca875d..1e2853a69`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only). Round 2 finding 2 closed (published recovery moved out of `SubmissionSink`); two blockers remain, triggering an architectural audit (>3 rounds threshold reached):
  1. **R3-1 — Mixed-owner replay still exceeds REQ-012 statement ceiling:** `scheduler.rs:180–196` partitions waiting candidates by authority and runs one Bifrost statement per owner (`admission.rs:690–710` asserts 2 statements for 2 owners; 50 distinct owners cost 50 statements). Meet the approved ceiling while preserving attribution, or obtain a specification revision explicitly permitting per-authority lookup costs.
  2. **R3-2 — Saturation discards replay recovery even when matching proof exists (REQ-005):** `scheduler.rs:165–176` caps waiting replays at 1,024 (below `SubmissionSink`'s 16,384 submission cap) and discards overflow candidates (losing both published lookup and live-original reports). Preserve bounded async operation while retaining a recovery path for all accepted replay candidates.
- **Architectural audit (`1e2853a69`, Astra 6.3 medium, read-only) & maintainer decision:**
  - **R3-1:** Resolved by approved **SPEC-verification-retirement revision 2** clarifying REQ-012's prior schedule occurrence lookup budget as per accepted authority scope (preserving `.serving(authority)` subject attribution), plus confirming autonomous tenant-maintenance SYSTEM reads for TASK-008 retirement pages.
  - **R3-2:** Maintainer approved deleting the second `1,024`-entry drop-on-overflow replay queue and retaining bounded scheduler candidate ownership through replay resolution/reporting (`Reserved -> Staged -> Decided -> [Fresh/Refused -> Release | Live/Published replay -> Resolve & Report -> Release]`).
- **Round 4 (`d511c2c45..79c54134b`, delta `1e2853a69..79c54134b`):** **PASS** (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2). Both R3-1 and R3-2 closed; 19/19 focused journeys, 237 SQL tests, reservation, Clippy, formatting, tenant isolation, dependency checks, and `git diff --check` verified.
- **Integrated:** PR #342 squash-merged to `main` at `16a7bffcc` (verified cleanly integrated on `main` atop `#341`).

## TASK-003 — Protect manual submissions without retaining execution identity forever

- **Round 1 (`16a7bffcc..43eaf84d0`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2).
  1. **Manual admission can return 202 without a durable execution** (REQ-002, REQ-003): `jobs.rs:62–65,236–238` silently skips a missing Verifier Card while `accept_submissions` / `SubmissionSink` / `service.rs` still returns 202 with a nonexistent execution ID and no key mapping. Return 202 only for a confirmed durable admission, replay, or recorded refusal.
  2. **Lost commit replies can permanently suppress keyed group activity** (REQ-004, REQ-006): when a grouped keyed submission commits, its reply is lost, and another worker advances the execution beyond revision 0 before writer recovery, `SubmissionSink::confirm` passes no selected-history proof so `lifecycle_write` returns `None` while the ordinary publisher carries no input activity (`submissions.rs:450–477,641–671`, `publication.rs:272–275,323–330`). Ensure recovered executions still schedule their confirmed keyed group input once.
  3. **Served HTTP and MCP contracts promise 5-minute expiry before TASK-007 activation** (REQ-013, TASK-007): `routes.rs:292–296` and `verification.rs:124–130` advertise 5-minute retry expiry on the installed schema where keys remain held while the job row exists. Keep served descriptions accurate for the installed schema until TASK-007 activates the prospective schema.
  4. **Incomplete read-cost and wait evidence** (REQ-012): add 1-and-50 `StatementCapture`, exact returned execution identities, and large-seeded `EXPLAIN` for `current_lifecycles`; verify exact returned execution identities in `keyed_batches_cost_the_same_statements_at_any_size`; and account for the key-assignment statement in wait accounting.
  - Advisory (non-blocking): assert the exact MCP conflict code in `pg_verification_routes.rs:565–586`, and avoid quadratic linear scans over returned lifecycle rows within a batch.
- **Round 2 (`16a7bffcc..3a15e50b9`, delta `43eaf84d0..3a15e50b9`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only). Round 1 findings 1–3 and both advisories closed; two blockers remain:
  1. **R2-1 — Lost commit reply can turn a replay or conflict into a new execution** (REQ-003, REQ-004): `submissions.rs:597–604,664–687` marks `Attempt::Sent` only for accepted/refused items, leaving replays and conflicts `Unwritten` so recovery after expiry re-admits them as fresh executions. Preserve every manual decision across uncertain commits (never silently re-admit without proven rollback) and cover a same-key batch (winner + replay + mismatch) with lost reply and recovery past expiry.
  2. **R2-2 — Lifecycle statement capture measures 2 and 51 IDs instead of 1 and 50** (REQ-012): `pg_verifier_executions.rs:1409–1415` appends an absent ID to each measured input. Measure exact sizes 1 and 50 and check absent IDs separately.
- **Round 3 (`16a7bffcc..6a79f7777`, delta `3a15e50b9..6a79f7777`):** **PASS** (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2). Both R2-1 and R2-2 closed; 1 SQL test, 8 journeys (+ 6 repeat runs), 1 unit test, Clippy, formatting, and `git diff --check` verified.
- **Integrated:** PR #343 squash-merged to `main` at `f2be37bcb` (verified identical to reviewed `9ae627d7e`).

## TASK-004 — Recognize an earlier selection and deliver the next verdict change

- **Round 1 (`f2be37bcb..f852146d5`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2).
  1. **R1-1 — Group lookups violate `wyrd-sql/AGENTS.md` tenant-query rule:** `grouped.rs:52–63,69–79` add redundant manual `data_tenant_id = wyrd.current_tenant()` predicates on `TenantConn` queries. Remove them and re-verify both indexed `EXPLAIN` plans.
  2. **R1-2 — Group replay proof does not establish stable dispatch IDs** (REQ-006): `pg_verifier_executions/completion.rs:1113–1126,1177–1202` discard dispatch IDs before comparing replay observations. Retain and assert exact dispatch ID preservation across individual and mixed-batch replay.
  3. **R1-3 — 50-selection proof does not pin the 1-statement holder-lookup ceiling** (REQ-012): `pg_verifier_executions/admission.rs:411–425,437–462` compare total counts across 1 and 50 without asserting holder lookup count == 1 at each size. Isolate and count holder lookups == 1 at both 1 and 50.
  - Advisory (non-blocking): clarify timestamp-tie evidence description (`completion.rs:1137–1154`) and prospective vs installed baseline doc comment (`src/queries/verifier_executions/completion.rs:309–318`).
- **Round 2 (`f2be37bcb..c906a8240`, delta `f852146d5..c906a8240`):** **PASS** (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2). All three Round 1 blockers and both advisories closed; 78/78 SQL tests, EXPLAIN plans, 12 group journeys, Clippy, formatting, tenant isolation, and `git diff --check` verified. (Note for TASK-007 cleanup: `verifier_executions.rs:126,151` from TASK-003 carry the same manual tenant predicate to clean up during cutover.)
- **Integrated:** PR #344 squash-merged to `main` at `f40876516` (verified identical to reviewed `296640331`).

## TASK-005 — Resume a GitHub review after its jobs have gone

- **Round 1 (`f40876516..068e2e5ea`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2).
  1. **R1-1 — Delivery recovery reads unbounded lists** (`AGENTS.md`, REQ-012): prospective tenant and execution discovery queries (`pull_requests.rs:175–179,197–200,1383–1416`, `github_delivery.rs:263–281`) lack limit/cursor pagination and `fetch_all` everything. Make discovery bounded and keyset-paged in stable order, verifying subsequent pages when earlier executions already have outcomes, with 1/50 StatementCapture and seeded EXPLAIN.
  2. **R1-2 — Changed evidence-subscriber reads lack required verification** (REQ-012, `AGENTS.md`, `TESTING.md`): add prospective SQL 1-and-50 `StatementCapture` (exact subscriber identities) and seeded `EXPLAIN` for the member-based subscriber lookup and wake predicate (`pull_requests.rs:346–358,377–387`), and run the affected `pg_deferred_evidence` journeys under `server_verification`.
  3. **R1-3 — Lost-lease extraction assertions can conceal an incorrect marker** (REQ-002, Acceptance 2): `pg_verifier_executions.rs:4496–4547` checks the marker only after rolling back a subsequent valid completion. Assert the member stays unmarked immediately after the stale individual and batched completions before any rollback.
  - Advisory (non-blocking): compare the exact reservation digest in `pg_github_delivery_history.rs:551–557` and preserve measured vs source-derived distinction in wait accounting.
- **Round 2 (`f40876516..4dbf3b2b5`, delta `068e2e5ea..4dbf3b2b5`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only). R1-3 and both advisories closed; two verification gaps remain under REQ-012:
  1. **R2-1 — Installed-schema recovery lacks indexed pagination proof:** `pull_requests.rs:206` pages installed discovery by `(pr_observed_at, execution_id)`, which does not match the installed index order (`20261114000000_pull_request_admission.sql:58`), and seeded EXPLAIN covers only the prospective schema. Either demonstrate indexed, bounded recovery on the installed path (EXPLAIN + 1/50) or preserve the existing installed implementation until TASK-007 while keeping prospective keyset pagination isolated.
  2. **R2-2 — Subscriber and wake measurements can miss additional statements:** `reviews.rs:561` filters `StatementCapture` solely to `verification_pr_members`, hiding any extra `verification_queue` or binding statements. Count all statements in the isolated measurement span at both 1 and 50 items.
- **Round 3 (`f40876516..5816529d7`, delta `4dbf3b2b5..5816529d7`):** **PASS** (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2). Both R2-1 and R2-2 closed; 8/8 focused SQL tests, 3/3 recovery journeys, Clippy, formatting, and `git diff --check` verified. Advisory (non-blocking): clarify `github_delivery.rs` doc comment that pagination currently applies to prospective schema (until TASK-007).
- **Integrated:** PR #345 squash-merged to `main` at `1382156cc` (verified identical to reviewed `e7f110fc8`).

## TASK-006 — Inspect and cancel settled work after the queue forgets it

- **Round 1 (`1382156cc..f82a258f5`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2).
  1. **R1-1 — Conflicting published Verifier identities can establish cancellation authority** (REQ-011, Acceptance 1–2): `published.rs:324–342` compares origins but retains the first valid summary without comparing `verifier_card_uid`, so contradictory lifecycle versions can authorize inputless repeat cancellation depending on row order. Reject conflicting published Verifier identities in the shared reader and cover both row orders plus a matching-UID positive control in the pure unit tests.
  - Advisory (non-blocking): also reject undecodable later summaries (`published.rs:324–333`) and cite reusable seeded PostgreSQL EXPLAIN evidence for the unchanged queue lookup.
- **Round 2 (`1382156cc..ce501e1db`, delta `f82a258f5..ce501e1db`):** **PASS** (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2). R1-1 and both advisories closed; 3/3 `published` unit tests, Clippy, formatting, and `git diff --check` verified alongside Round 1 journey evidence (`19bbdd779`).
- **Integrated:** PR #346 squash-merged to `main` at `4e1a0fbb9` (verified identical to reviewed `d9eb607fa`).

## TASK-007 — Install the producer-owned layout and serve mixed batches

- **Round 1 (`4e1a0fbb9..f95c9dc67`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2).
  1. **R1-1 — Queue behavior still depends on producer identity** (REQ-001, Acceptance 1): `verifier_executions.rs:2971–2989,3015–3016` still decode frozen inputs from `ExecutionOrigin` on claim/publication, and `completion.rs:37–46,246–289` still branch on `e.origin = 'group'` and orchestrate group verdicts, dispatches, and PR extraction inside the queue. The `import` test (`pg_verifier_executions.rs:2621–2628`) never claims or publishes. Derive claim behavior from the existing input contract, move producer-specific settlement decisions to their owners while preserving shared fencing, atomicity, lock ordering, and batching, and prove another producer using existing input/provenance contracts works end-to-end with only its own implementation and server wiring.
  2. **R1-2 — Migration can silently discard existing producer decisions** (REQ-009, REQ-013, Acceptance 1–2): `20261221100000_verification_retirement.sql:15–21` implicitly fails only on populated `operator_dispatches`, not on a populated `verifier_executions` queue with 0 dispatches (silently dropping retry keys, group selections, and PR membership columns). Refuse incompatible populated verification state before destructive schema changes, and add a migration integration test starting at `verification_progress` with a populated queue and empty dispatch table verifying refusal, preserved decisions, and an unchanged migration ledger.
  3. **R1-3 — Required recovery evidence is incomplete** (REQ-002, REQ-008, REQ-012, Acceptance 4): establish passing evidence for takeover (`selected_work_survives_a_racing_approval_and_takeover`) and restart publication through the combined ordinary installation, record exact selectors/revisions/outcomes, and re-verify affected completion and claim journeys after R1-1.
  - Advisory (non-blocking): update `architecture/operations/deployment-and-release.md:286–298` to name both forward migrations (`verification_progress` and `verification_retirement`) and the writer-stop boundary.
- **Round 2 (`4e1a0fbb9..a992ae99e`, delta `e0f873c19..a992ae99e`):** **PASS** (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2). All three Round 1 blockers and the deployment advisory closed: claim derives input from stored columns without branching on `origin`, queue completion owns only the lease fence while `Completion::settle_many` coordinates winner-only producer settlement within the caller's transaction, the migration locks both tables and refuses populated state before destructive DDL, and combined-installation recovery evidence covers takeover, runner reclaim, restart publication, dispatch revocation, and GitHub recovery (SQL 113/113, mixed writer 1/1, `server_verification` 16/16, `server_registry` 10/10, upgrade 1/1, Python 1/1, OpenAPI 30/30, focused Clippy/fmt/deps/tenant-isolation/docs/codegen, `git diff --check`). Advisory (non-blocking): note in evidence that claim reads `origin` for provenance only (not behavior selection) and the `import` tests exercise downstream paths via post-admission/trigger substitution while shared enqueue accepts arbitrary producer names by inspection.
- **Integrated:** PR #347 squash-merged to `main` at `e2aa4083c` (verified identical to reviewed `2bc1ebc68`).

## TASK-008 — Drain eligible jobs and prove the rebuild on a fresh installation

- **Round 1 (`e2aa4083c..c2dbe1a56`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2). Deferred full `mise run gate` does not independently block local slice acceptance (reserved for CI / integrated rebuild closeout on `main`, kept explicit). Five blocking findings:
  1. **R1-1 — Quiet tenants can starve under sustained arrivals** (High, REQ-010): `runner/retirement.rs:153–180` exhausts each tenant on the first discovery page before discovering the next 64, allowing a busy tenant to starve later tenants and stall gauge refreshes. Bound per-tenant sweep work or interleave discovery with continued work, and prove progress beyond the first discovery page.
  2. **R1-2 — Settled-page query can scan an entire active backlog** (High, REQ-010, REQ-012): `wyrd-sql/.../retirement.rs:42–49` filters `settled_at IS NOT NULL` via the general tenant/execution index, traversing 50,000 active jobs before the first settled job (hidden by the all-completed EXPLAIN fixture at lines 277–286). Provide bounded indexed access (forward migration if a new partial index is required — never edit applied migrations) and verify EXPLAIN on a sparse settled population.
  3. **R1-3 — Retention gauges omit proven jobs skipped during deletion** (Medium, REQ-010): `runner/retirement.rs:227–236,310–313` removes proven jobs from gauges before `FOR UPDATE SKIP LOCKED` deletion and discards removed IDs, so locked proven rows report zero retention. Account for deletion deferrals and verify count and age while locked and after release.
  4. **R1-4 — Required unused-history byte accounting is missing** (Medium, REQ-013): `selected_progress/retirement.rs:743,818–821` compares only aggregate history row counts. Supply separate unused-history vs protected-evidence byte accounting for the controlled cohort (no history reclamation).
  5. **R1-5 — Adjusted cancellation assertion can accept an obsolete publication** (Medium): `pg_verification_runtime.rs:3782–3810` `told || owed` can match the initial pre-cancellation `pending` version. Compare the published lifecycle version and status against the released queue version, or require that version to remain owed.
- **Round 2 (`e2aa4083c..1989a282c`, delta `d6b1ce5ef..1989a282c`):** **PASS** (Astra 6.3 medium, read-only, under approved `SPEC-verification-retirement` revision 2). All five Round 1 blockers closed: interleaved tenant discovery with 1-page-per-round bounded sweep (`a_busy_tenant_never_holds_up_a_sweep`), forward partial index migration `20261222100000_verification_queue_settled.sql` with sparse-settled EXPLAIN (50,000 active before 60 settled), `Reason::Deferred` accounting for lock-skipped proven rows, separate protected vs unused history byte accounting (30-byte unselected revision), and exact released lifecycle version/`pending` status or publication-owed assertion (SQL 110/110, proof unit 6/6, focused journeys 8/8, mutation evidence, focused Clippy, `fmt:check`, `check:deps`, `check:tenant-isolation`, `codegen:check`, `git diff --check`). Advisory (non-blocking): update `architecture/operations/deployment-and-release.md#verification-queue-installation` to name the third index-only migration (no spec revision needed). Full eight-shard `mise run gate` / CI and integrated rebuild acceptance remain open for integrated change review on `main`.
- **Integrated:** PR #348 squash-merged to `main` at `c830090eb` (verified identical to reviewed `c30331b0f`).

## Integrated Change Review (`main`)

- **Round 1 (`c830090eb`):** `FIX_REQUIRED` (Astra 6.3 medium, read-only, `$wyrd-change-review` under approved `SPEC-verification-retirement` revision 2). All 8 slices (#340, #342–#348) verified 1:1 on `main` with no missing production slice or core retirement protocol regression. Open items to close before final PASS and completion:
  1. **F1 (Blocking — Governance oversized file growth):** `crates/wyrd/wyrd-sql/tests/integration/pg_migration.rs` grew `2,976 -> 3,229` and `crates/wyrd/wyrd-testing/tests/server_verification/pg_verification_runtime.rs` grew `7,095 -> 7,096` above the 2,500-line ceiling ratchet. Extract cohesive submodules from both files so both shrink `<=` their pre-TASK-007 baselines (`2,976` and `7,095`), preserving all assertions, and verify governance against `4e1a0fbb9`.
  2. **F2 (Blocking — Per-producer retained storage accounting, REQ-009, REQ-013):** Extend the integrated retirement journey (`selected_progress/retirement.rs`) to separately account for retained storage across all five producer stores (temporary submission keys, binding schedule/state, group selections, PR membership, and dispatches) while preserving protected and unused history byte assertions.
  3. **F3 (Advisory — Installation docs):** Update `architecture/operations/deployment-and-release.md#verification-queue-installation` to name all three forward migrations (`20261220100000_verification_progress.sql`, `20261221100000_verification_retirement.sql`, `20261222100000_verification_queue_settled.sql`).
  4. **F4 (Administrative):** Mark `TASK-008-retire-jobs.md` `status: complete` and record PR #348 / `c830090eb` in `review.md`.
  5. **CI / Integrated Gate:** Await/verify GitHub Actions eight-shard `gate:*` evidence on the repaired `main` revision (separating pre-existing unrelated `examples/quickstarts/rust/Cargo.toml` lint inheritance and `test_verify_in_real_time.py:619` Python type-check failure from packet-owned gates).
- **Repair PR review (`c830090eb..1f8bc6fc4`):** **PASS** (Astra 6.3 medium, read-only, `$wyrd-task-review`). F1 (`pg_migration.rs` 2,856 <= 2,976; `pg_verification_runtime.rs` 6,961 <= 7,095; zero file-growth violations against `4e1a0fbb9` and `origin/main`), F2 (independent row and `pg_column_size` byte accounting across all five producer stores), F3 (all three forward migrations documented in `deployment-and-release.md`), and F4 (TASK-008 marked complete and PR #348 recorded) all closed cleanly; 32/32 SQL, 5/5 journeys, focused Clippy, `fmt:check`, `check:docs`, and `git diff --check` verified. Final integrated acceptance awaits eight-shard gate verification and Round 2 `$wyrd-change-review` on repaired `main`.
- **Round 1 repair (awaiting independent review):** F1 moves shared fixtures out of both oversized files, so every test keeps its full name: `pg_migration.rs` is 2,856 lines and `pg_verification_runtime.rs` 6,961. F2 is recorded in [TASK-008 entry 5](tasks/TASK-008-retire-jobs.md#acceptance). F3 names the three migrations in the installation section. Focused runs passed: 32 migration and progress SQL tests, the retirement journey and the 4 fitter tests whose helpers moved, Clippy on both test targets, `fmt:check` and `check:docs`. `lint:workspace:governance` against `4e1a0fbb9` still exits nonzero on `examples/quickstarts/rust/Cargo.toml` alone. The integrated gate (item 5) remains open.
