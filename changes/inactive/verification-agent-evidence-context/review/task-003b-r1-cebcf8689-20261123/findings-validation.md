# TASK-003B-R1 independent findings validation

## Subject and scope

Candidate `cebcf868973965e9d22880b7dfc973dd32711fcb`; test commit
`139229c04c92885e2bf4e81ce8ada4e5ecccab09`; prior candidate/base
`a7d3a037f7e3893780252ef540bffa29de831d0e`. The two commits form the direct
remediation chain. Original checkpoint `9b31998b280ab1b28b57bde6c34aaec8dd0cb48f`
and pinned source `05fc05138a0a72d59a2fd9b96fae5e6e4ad6f285` remain context.
HEAD matched the candidate throughout inspection.

This fresh ponytail-rev checked the latest diff, original task acceptance,
R1 closure entries, prior validated finding and behavior/domain/invariant
reports. Read the task-review skill, repository instructions, relevant
spec-driven-development, Rust, maintainer and testing guidance, and Bifrost
acceptance/recovery authority (`architecture/bifrost-design.md:1088–1101`).
CodeGraph preceded source navigation. No nested AGENTS.md exists under the
affected Vala owner tree.

The direct integration instruction governs: no separate spec, historical RED
or benchmark is required. Review covers prior closure and affected SQL/WAL
recovery; unchanged integration evidence is carried forward rather than
reopening the parent's feature review. The only source delta is 31 insertions
and three deletions in the existing test/rustdoc in `scribe/shards.rs`. Other
delta paths record prior review and add closure evidence. No production,
contract, generated artifact, migration, SDK, dependency or configuration changed.

## Prior finding disposition

### FIND-TASK-003B-1 — CLOSED

**Classification:** EVIDENCE_GAP. **Requirement:** original TASK-003B acceptance
3 requires accepted history to survive restart while rejected rows remain
rejected. The prior positive embedded cases bypassed SQL acceptance authority;
the real-SQL crash case ended after retry acceptance. This review establishes
the missing positive seam without asserting a former production defect.

Source and assertion checks:

- `shards.rs:9210–9253` starts repository `PgFixture`, shares its real
  `ValaPostgres`, tenant, WAL root and node, and constructs each requested writer
  epoch with a fresh `Memtable::new()` and `control_postgres = Some(...)`.
- The existing crash/refusal proof remains intact: the group blocks before its
  fence transaction commits, the owner drops, every original ACK is closed,
  and the durable fence query is empty. Epoch 2 replays and asserts zero rows
  (`:9303`). The same three batch IDs retry through `process_group`; each ACK
  must resolve successfully before the live count of three is checked
  (`:9305–9310`). The prepared fixture supplies one real row per batch
  (`:7448`, `:7951`).
- New code drops that accepted owner, queries `vala.scribe_batch_commits` through
  a separate pool connection for the exact tenant and batch IDs under writer
  epoch 2, and requires three committed rows (`:9312–9326`). This proves durable
  acceptance survives loss of that owner's memory; it does not fabricate
  fences or transfer the previous memtable into the new owner.
- Epoch 3 uses the same WAL root and PostgreSQL authority, replays through the
  existing helper and requires three restored rows (`:9327–9335`).
  `replay_into_owner` (`:8048–8079`) runs the production WAL replay IO operation,
  drives actual owner commands and requires successful stream completion.
  Its `fences: None` does not bypass the owner's SQL resolver: that optional
  input belongs to the WAL reader's corrupt-tail lookup.
- Production `prepare_replay_state` (`:1756`) calls `resolve_replay_fence`
  before Arrow restoration. The configured resolver suppresses Unfenced and
  Suppress outcomes and retains Restore (`:1932–1985`).
  `resolve_replayed_commit` (`:2040–2086`) constructs the recorded
  tenant/table/batch, version, digest, slice and WAL/request identity, obtains
  the tenant's connection and calls SQL `resolve_replay`.
  `vala-sql/src/queries/scribe_batch_commits.rs:230–260` requires canonical
  coordinates and matching identity for Restore; absence gives Unfenced and
  other attempt coordinates give Suppress. The helper does not inject this
  answer or replace the SQL boundary with a mock.

The combined assertions distinguish the relevant broken implementations. A
resolver bypass fails the existing epoch-2 zero-row assertion; suppressing all
replay fails the new epoch-3 three-row assertion. Unavailable authority cannot
silently count as positive proof because replay must complete successfully and
restore rows. The assertions were extended, not weakened, and rustdoc now
explains the additional restart and panic conditions. No new harness or
production hook was introduced.

One evidence-description limit matters: R1's implementation record says the
third replay necessarily sees both attempts and bypass would restore six there.
That is not needed or established. The first replay's suppression returns a
retirement; `execution_lanes.rs:2630–2632` and `:2677–2696` advance the original
stream's manifest and retire its segments. The old attempt may therefore be
cursor-suppressed or retired by epoch 3. Replay accumulators also separate
streams (`replay.rs:309–339`), so cross-epoch batches are not merely deduplicated
by a shared batch-ID set. Closure rests on the two sequential negative and
positive assertions, not the six-row counterfactual. This descriptive
overstatement creates no remaining behavioral evidence gap.

R1 records the exact repository-Postgres/migration-wrapped nextest invocation
for `scribe::shards::tests::group_commit_crash_between_sync_and_fence_restores_nothing`,
resolved to one test and passed 1/1 (1006 skipped). It records `mise run fmt`,
`mise run lints` and `git diff --check` successful. The execution is bound to
test commit `139229c04`; its child candidate changes only evidence. Independent
`git diff --check a7d3a037f cebcf8689` also passed here. No additional raw-log
archive format is required by authority. No test was rerun by this validator.

## Reconciled original acceptance matrix

| Existing acceptance entry | Reconciliation | Status |
| --- | --- | --- |
| 1. Both inputs survive | Carry forward prior validated merge parents/ancestry, checkpoint session/runtime preservation, historical source-worktree limit and Git evidence. This remediation changes no integrated production input and does not invalidate those checks. | PASS |
| 2. Existing Agent and MCP journeys still work | Carry forward prior validated exact ToolId/Card scope, tenant/egress/refusal/revocation, protected MCP credential opening, session request/journal assertions and recorded focused passes. No related source, fixture or dependency changed. | PASS |
| 3. Tracking still uses Bifrost correctly | Carry forward five shared-lifecycle built-ins, deterministic IDs, partial-delivery/completeness and real server/SDK/CLI/MCP evidence. Existing SQL-backed unfenced rejection is preserved; the extended real-SQL/WAL owner test now proves acknowledged epoch-2 batches restore in a fresh epoch-3 owner. FIND-TASK-003B-1 is closed. | PASS |
| 4. Parent behavior and projections survive | Carry forward prior validated permission/KMS ownership, disposable migration rename, Forge accounting, citation reconciliation, exports/stubs and generated/native projection evidence. No affected implementation or dependency changed. Prior limitations remain as recorded. | PASS |

## R1 closure entries

| Existing closure entry | Evidence | Status |
| --- | --- | --- |
| 1. Accepted recovery uses real SQL authority | Awaited retry ACKs; committed epoch-2 SQL fence count; fresh epoch-3 owner with configured control Postgres and same WAL; completed production replay and exactly three restored rows; prior no-ACK/no-fence/zero-row checks preserved. Exact focused run recorded 1/1. The combined-test discrimination above accounts for WAL retirement. | PASS |
| 2. Record the bounded closure | Original acceptance entry 3 now cites the assertion, run and source commit. Existing limitations and historical review verdicts are retained. Test commit touches only the test/rustdoc; candidate records evidence and prior reports. Format/lint/diff results are recorded. | PASS |

## Coverage, limits and recommendation

The prior independent domain and invariant reports remain applicable to
unchanged security, SQL, migration, recovery and memory boundaries. This fresh
validation traced the changed recovery proof through the actual SQL capability,
tenant, WAL reader, owner and retirement path. No new production owner,
contract or material boundary change needs another specialist. No new blocking
finding was discovered, so no separate focused finding-validation pass is
required. Only this report was written; source/task files were not edited.

Historical runs are supplied by the committed task record and checked against
actual assertions and selectors. Carry forward prior limits: no live
Slack/PagerDuty smoke, no unfinished Python/TypeScript experiment recording
journeys, no retained-database upgrade claim, and no full Bifrost rerun after
its focused Forge fixture repair. The prior full-import-range EOF whitespace
limit also remains disclosed in the prior validation. None is expanded or
waived by R1.

Recommendation: **PASS**. All four acceptance entries and both R1 closure
entries have credible proof within the authorized integration scope; no
blocking finding remains. TDD: **NOT_APPLICABLE** by explicit instruction.
Benchmarks: **NOT_REQUIRED**.

Skipped: test/build reruns, raw-log reconstruction and whole-upstream review.
Risk: runtime execution is evidenced by the committed record; the third-replay
six-row counterfactual is not relied upon.
