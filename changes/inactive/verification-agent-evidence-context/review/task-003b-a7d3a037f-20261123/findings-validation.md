# TASK-003B independent findings validation

## Subject and authority

Candidate `a7d3a037f7e3893780252ef540bffa29de831d0e`; destination checkpoint `9b31998b280ab1b28b57bde6c34aaec8dd0cb48f`; merge `d85a22b8d34a6e0dd0faaa5647f67895a0811422`; pinned source `05fc05138a0a72d59a2fd9b96fae5e6e4ad6f285`. HEAD remained the candidate. The governing contract is the maintainer-directed TASK-003B integration task. No separate spec, TDD history or benchmark is required.

This fresh validator read the task, task-review skill, primary/domain/invariant reports, Git verification, implementation-execution and testing rules, maintainer guidance, and the relevant Bifrost recovery authority. CodeGraph preceded source navigation. Independently inspected merge-resolution hunks, permission identity assertions, the external credential-open path, Python/TypeScript citation journey assertions, preserved session/tracking owner comparisons, migration rename, and production/embedded replay fixtures. No source/task edits, commits, builds or tests were performed.

## Proposal validation

The behavior and domain reviewers propose no blocking findings. Their empty finding sets were checked against assigned requirements and proof rather than accepted as coverage by themselves. The invariant reviewer proposes one finding.

### INV-1 — CONFIRMED; retained as FIND-TASK-003B-1

**Classification:** `EVIDENCE_GAP`. **Requirement:** TASK-003B acceptance entry 3 requires establishing accepted history survives restart while rejected rows remain rejected. `architecture/bifrost-design.md:1088–1101` requires committed acceptance authority for WAL-dependent recovery and recoverability of accepted writes.

**Starting conditions and trigger:** A deterministic tenant/table/batch write has received acceptance, its canonical WAL and SQL fence survive, and the next writer epoch recovers after memory loss. **Expected:** canonical accepted rows restore exactly once; never-accepted provisional attempts remain absent. **Missing proof:** the cited positive restart tests do not exercise the production SQL acceptance decision, while the SQL-backed restart case proves only rejection and subsequent live retry acceptance.

Independent source checks:

- `scribe/tests/pg_scribe_restart.rs:92–100` and `:131–145` instantiate `ScribeImpl::new_for_embedded_with_deps` and assert restored rows/generations. `scribe/tests/scribe_persistence_path.rs:1582–1605` also constructs embedded recovery. These have no control Postgres.
- `scribe/shards.rs:1932–1955` returns before durable fence resolution when `control_postgres` is absent. With Postgres it suppresses `Unfenced` and `Suppress`, retaining `Restore`. Embedded restoration therefore cannot prove the production positive decision.
- `scribe/shards.rs:9205–9308`, `group_commit_crash_between_sync_and_fence_restores_nothing`, constructs owners with real repository Postgres, interrupts before fence commit, asserts no ACK/no fence, replays epoch 1 into epoch 2 and asserts zero rows, then accepts retry IDs and asserts one live row per batch. It stops before restarting those accepted retries.
- `replay_into_owner` at `shards.rs:8048` drives the real owner command/fence/memtable path and has only that one call. The other SQL-backed replay fixture inspected at `:7422` checks published-range suppression, not canonical accepted WAL restoration. No equivalent executed positive owner/SQL restart assertion was located in the cited proof.
- The recorded complete redux lane includes lib tests (`mise.toml:394–401`). That establishes execution of the existing negative and embedded cases, not a positive SQL recovery assertion they lack.

**Consequence:** a regression suppressing every production replay candidate could pass the cited real-SQL negative recovery assertion and embedded positive recovery cases. This does not establish an implementation defect; production source appears consistent. It leaves an explicit integration acceptance claim unproved.

**Smallest testable correction:** reuse or extend the existing real-Postgres/WAL owner fixture after the accepted retry, reopen against the same WAL and SQL in a next writer epoch, and assert exactly the accepted rows restore once. Preserve existing never-accepted, ACK and retry assertions. An already-existing equivalent executed test closes the finding without new code. Otherwise add only this focused assertion path, execute its exact nextest selector with repository Postgres, and record the result in acceptance entry 3. No production change, new recovery mechanism, broad lane, benchmark or whole-upstream review is required.

This is the discovery reviewer's proposal independently validated here; no new validator-originated blocker is retained.

## Reconciled acceptance matrix

| Existing acceptance entry | Implementation and proof reconciliation | Status |
|---|---|---|
| 1. Both inputs survive | `git-verification.md` establishes exact merge parents, both ancestors, unset MERGE_HEAD and no tracked source edits. Candidate differs from merge only in task evidence. Independent comparison found checkpoint session runtime and Experiment service/history preserved. Primary review verifies retained R2/R3 documentation and task records. Source-worktree historical nonmutation is recorded rather than reconstructible here. | PASS |
| 2. Existing Agent and MCP journeys still work | Session tests retain real request construction/journal replay assertions. Domain source traces exact ToolId/Card scope, tenant transaction commit before `OperatorSecrets::open`, per-call failure containment and boot registration. Exact-tool, revocation, tenant/destination and protected independent-remote journeys assert upstream-call exclusion or exact integration credentials. Candidate records session 33/33, permission 35/35, runtime 2/2, MCP/trial 6/6 and Agent-source/discovery 8/8, plus affected server/CLI coverage. | PASS |
| 3. Tracking still uses Bifrost correctly | Five built-ins adopt universal replay authority without flags; unchanged Experiment owners retain deterministic IDs, accepted partial delivery and completeness. Recorded server 5/5, Rust SDK/authoring 23/23, CLI and MCP journeys credibly prove live tracking; source/assertions prove SQL-backed unfenced rejection. Positive accepted canonical recovery through SQL lacks required proof: FIND-TASK-003B-1. | FAIL |
| 4. Parent behavior and projections survive | Domain/invariant review and independent source checks support shared permission/KMS ownership, migration 100% rename with unchanged SQL under declared unpublished/disposable scope, export/stub parity and citation fixture reconciliation. Python and TS journey assertions retain three-turn correction and exact citations; recorded authoring/verification runs, SQL/identity/gateway/contact regressions, Rust examples, generated-output checks and final lint/type/native checks support the touched integration surfaces. | PASS |

## Specialist applicability and proof limits

Selected specialists are sufficient for this integration: domain review owns permission/KMS/tenant/outbound and failure isolation; invariant review owns SQL acceptance/WAL recovery, history coordination, migration collision and shared memory. Primary review owns cross-tier consumers, ordinary repository rules and Git scope. No material new owner or abstraction justifies another maintainer reviewer; failure propagation/recovery is explicitly covered by domain and invariant assignments. A separate repo/system reviewer would duplicate their scoped work. All selected reports are present.

The following limits do not create additional findings:

- The prescribed command is `git diff --check`, without a required full checkpoint range. The clean-tree invocation is recorded successful; independent full-range checking exits 2 on nine inherited EOF blank lines. Eight are under `changes/active` and one is `examples/finance-release/finance_service.ts`; the task inaccurately groups all nine under `changes/active`. Root Git evidence preserves the exact outcome. No authority prescribes a passing full imported-range whitespace gate, so this is a disclosed inherited formatting limit, not a waived mandatory gate.
- The Bifrost lane ran 1081/1082, then its exact Forge test passed after a test-only correction. The revised equality accounts for retained Scribe encoder bytes and still requires zero Forge bytes, root accounting, successful rewrite and no spill leak. Other assertions/source were unchanged; repeating 1082 tests is unnecessary to validate that correction. The renewal fixture drops only a field rejected by the strict operation contract while retaining lifecycle/authorization assertions. Citation fixtures consume issued references and preserve their outcome assertions. Tests were adapted to contracts, not weakened to erase failures.
- Python/TypeScript experiment journeys were not run. This task preserves the Rust-owned tracking baseline and assigns further SDK recording work to TASK-004; source search found no existing Python/TypeScript experiment-tracking journey omitted from the claimed surface. The actually touched Python/TS authoring and verification journeys were executed. Requiring unfinished recording surfaces would expand integration scope.
- The migration record explicitly determines unpublished/disposable and records fresh-fixture application/idempotency. Repository ancestry and unchanged SQL support that bounded decision; repository source cannot prove every historical database state. No retained-database upgrade proof is claimed or required for the declared scope.
- Historical command outcomes are supplied by the committed candidate-bound task record. Assertions and selectors were checked against source. No authority requires raw log archives, so their absence alone is not a gap. Live Slack/PagerDuty smoke needs external credentials and is outside this task's required local integration proof. Boxing the unchanged awaited deployment future was compiled by recorded lints; no separate runtime change needs proof.

## Recommendation

**FIX_REQUIRED** for `FIND-TASK-003B-1` only. Available proof is inadequate for one settled acceptance claim, so this is an evidence gap requiring focused closure, not BLOCKED or a spec revision. The remaining acceptance entries pass within the stated integration scope. TDD is **NOT_APPLICABLE** and benchmarks are **NOT_REQUIRED** under the explicit instruction.

Skipped: re-execution, raw-log reconstruction and whole-upstream review. Risk: accepted SQL-authoritative WAL recovery remains unproved until the focused evidence gap closes.
