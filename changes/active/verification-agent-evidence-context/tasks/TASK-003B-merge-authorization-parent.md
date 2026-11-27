---
id: TASK-003B
kind: integration
status: complete
depends_on: [TASK-002, TASK-003A]
---

# Merge the authorization parent before continuing experiment tracking

## Outcome and authority

Integrate the committed authorization parent into `change/verdict-response-mapping`
so subsequent experiment SDK work builds on the current permissions, KMS and
Bifrost lifecycle instead of resolving those changes during feature development.
Preserve the behavior already delivered on both branches, including the current
session-result remediation and TASK-003A's Bifrost tracking history.

Authority is the maintainer's direct instruction on 2026-11-23 to create one
integration task without a spec or TDD. No spec, spec approval, RED phase or
test-first sequence is required. Use existing regression proof; add or repair a
test only where integration exposes a real coverage gap. This is integration,
not a new feature or a reopening of either branch's completed feature review.

Follow root and affected directory `AGENTS.md`, the relevant Experiment/Mcp,
security and Bifrost architecture sections, and
[bounded implementation execution](../../../implementation-execution.md).
The packet's [benchmark waiver](README.md) applies: no benchmark or new
performance instrumentation is required.

## Inputs, output and sequence

- Destination at planning: `change/verdict-response-mapping`, committed
  `571d0e4c242d90896fa9c7c475152a149627cd34`, plus its uncommitted session/runtime,
  tests, planning and review work. TASK-002 supplies external tool bindings and
  session-result behavior; TASK-003A supplies the tracking core to preserve.
- Source: `task/authorization-model/TASK-002` in `~/Documents/GitHub/wyrd`, pinned
  to `05fc05138a0a72d59a2fd9b96fae5e6e4ad6f285`. This includes the recovery-contact
  commit and the subsequent UI planning alignment. Merge the whole committed
  revision, not selected feature commits or a moving branch tip.
- Output: one integrated, verified baseline consumed by TASK-004, TASK-005 and later
  experimentation work. No further tracking feature implementation belongs here.

Before merging, inventory and preserve all tracked and untracked destination
work, including R2/R3 and task/review status. Handle the known documentation-only
[R3 correction](../review/task-002-r2-wt-571d0e4c2-20261123/TASK-002-R3-session-test-docs.md)
before checkpointing: verify its two rustdoc edits, complete either only if still
missing, run its formatting/content checks and record its implementation status.
The R3 file already records passing evidence; confirm the current content rather
than repeating completed work. Preserve historical review verdicts and carry
forward unchanged behavioral evidence. No new task-review round is a prerequisite
to this checkpoint, and this task does not initiate one.

Execution of TASK-003B includes creating the local destination checkpoint commit
and, after conflict resolution and successful verification, the local merge
commit. The executing agent performs both; do not ask the caller to choose who
commits or hand off with `MERGE_HEAD` set. Explicitly stage the inspected
session/runtime, tests, packet and review files, including TASK-003B and its
dependency updates; do not commit unrelated files or use a blanket `git add -A`.
Record the checkpoint's full SHA. Do not discard work, silently stash it, push or
change Git identity. The source worktree's uncommitted changes are excluded and
need not be committed or stashed to merge the pinned source. Leave it untouched.

Re-simulate against the destination checkpoint, then use `git merge --no-commit
--no-ff 05fc05138a0a72d59a2fd9b96fae5e6e4ad6f285` and resolve conflicts at existing
owners. Verify the resolved tree before creating the merge commit. After that
commit, run `git merge-base --is-ancestor` separately for the checkpoint and the
pinned source against HEAD, and record both successes and the merge SHA. At
planning, `git merge-tree --write-tree
--name-only HEAD 05fc05138` reported 24 conflicting paths; compile-time seams
also exist in files that merge cleanly. If the caller selects a newer parent,
refresh the source delta and conflict inventory before merging it.

## Required integration work

1. **Permissions.** Adopt the parent's pure contracts in
   `crates/wyrd-spec/src/auth/permission.rs`, its runtime checker/re-exports and
   general Card scopes. Port this branch's `PermissionScope::Tool(ToolId)`,
   `tool_invoke` handling and exact external-tool scope tests to the relocated
   owner. Do not restore the old runtime-owned contract or Verifier-only scope.
   Update callers, including Cards service, hosted blocks, startup SYSTEM
   authority and tests, for the new Permission/Card-scope and Principal shapes.
   Preserve current experiment access for tenant-wide editor/admin grants;
   per-Experiment authorization is a separate follow-up.
2. **External MCP and boot.** Replace `OperatorKeys` with the existing cheap-clone
   `OperatorSecrets` and its `open(tenant, &stored)` KMS path in
   `wyrd-server/src/mcp/external.rs`, updating construction and callers. Keep the
   tenant read committed before awaiting secret opening. Preserve registration,
   `[mcp]` configuration and egress policy alongside `[kms]` and the parent's
   startup refusal. Keep `WyrdTestServer::with_mcp_registrations`; adopt its KMS
   setup and drop obsolete `sealing_keyring` usage. Credential-open failure
   refuses the affected invocation, without forwarding Wyrd caller credentials
   or stopping unrelated server capabilities.
3. **Bifrost tracking.** The parent removes `DomainTable::FENCED_ONLY` and
   `BuiltinTableDefinition.fenced_only`; remove the five `FENCED_ONLY` constant
   declarations from the experiment table implementations and adapt their assertion
   to the parent's shared acceptance and replay model. Preserve accepted-only
   recovery, deterministic batch identities,
   idempotent retry and partial-delivery/completeness behavior. Do not restore a
   per-table lifecycle flag. The five history tables—runs, parameters, metrics,
   hardware and associations—remain in Bifrost. PostgreSQL remains responsible
   for existing running-state coordination and Card registry data.
4. **Migration collision.** Both branches use version `20261121000000`. For the
   branch-only `experiment_hardware_rows.sql`, establish whether it has been
   applied to a database that must be retained. If it is unpublished and used
   only by disposable fixtures, give it a unique version greater than the pinned
   parent's maximum (`20261123000000` at planning) and use fresh repository test
   databases. Preserve its SQL behavior. Never rename an applied migration in a
   retained database, reset that database or patch SQLx history automatically;
   report the required migration-history decision before proceeding on that path.
5. **Consumers and generated outputs.** Reconcile the conflicting Rust, Python
   and TypeScript tests/fixtures, including Python `verify/__init__.py` and its
   authored `.pyi` exports. Preserve registration, imports and `__all__` parity.
   Keep the external-tool security section within the parent's new permission
   model, and reconcile the two verification guides. Correct the server manifest
   comment that says it is never an MCP client. Regenerate workspace-hack with
   the existing Hakari commands under mise; validate the auto-merged Cargo.lock.
   Run `codegen:regen`, `docs:generate` and any affected native declaration build
   from their owners. Do not hand-merge generated files or generate Python stubs.

Paths locate work, not an allowlist. Follow compiler and regression failures to
all consumers needed for this integration. Add no compatibility alias, credential
owner, tracking store, new feature or permission widening. Preserve existing
security, tenancy, resource bounds and recording acknowledgement boundaries.
Report a material contract or retained-data decision rather than inventing one.

## Acceptance and execution evidence

Use these entries as the implementation record. Add actual assertion locations,
exact commands, outcomes and limitations in place; no RED evidence is required.

1. **Both inputs survive.** Record source, destination checkpoint and integrated
   revisions. Verify both fixed inputs are ancestors of the completed merge,
   inspect resolutions against both parents, and confirm the destination's
   checkpointed session/runtime and task-status changes remain. No unresolved
   conflicts or source-worktree mutations remain. Evidence: source `05fc05138a0a72d59a2fd9b96fae5e6e4ad6f285`
   (`task/authorization-model/TASK-002`), destination checkpoint
   `9b31998b280ab1b28b57bde6c34aaec8dd0cb48f` (explicitly staged; holds the
   session-result remediation, review records and this task), merge base
   `59a8eb28ec0ff387a71a4a9ade6aac3f66484912`, merge commit
   `d85a22b8d34a6e0dd0faaa5647f67895a0811422` with parents checkpoint then
   source. `git merge-base --is-ancestor 9b31998b… HEAD` exit 0;
   `git merge-base --is-ancestor 05fc0513… HEAD` exit 0; `MERGE_HEAD` unset;
   working tree clean. 24 conflicted paths were resolved at their owners and
   read against both parents; no conflict marker remains in the tree.
   TASK-002-R3 confirmed on the merged tree: both rustdoc blocks exist in
   `crates/skald/skald-agent/tests/integration/session_journal.rs`, and
   `mise run fmt` and `git diff --check` are clean. The source worktree was only
   read with `git -C`; its branch moved to `c27c06f79` during this task by
   someone else's commit, and the pinned SHA was used throughout. PASS.
2. **Existing Agent and MCP journeys still work.** Exercise session tool results
   through response construction and journal replay; failed results and media
   retain their meaning. Through the booted server and independent remote
   fixture, runtime/startup registrations resolve the same exact Mcp identity;
   protected calls use that tenant's integration credential. Other-tenant,
   destination, revoked-source and exact-tool refusals still prevent upstream
   calls. Prove the new permission owner and KMS wiring through the existing
   contract, runtime and public MCP tests. Evidence (all on the merged tree, Postgres
   lanes wrapped as `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && <cmd>"`): the first four starting commands below passed:
   skald-agent session lanes 33/33, `wyrd-spec` `auth::permission` 35/35
   (includes `external_tool_scope_covers_only_its_exact_card_and_tool`),
   `wyrd-runtime` `permission::` 2/2, `wyrd-mcp` `external::pg_tests::` plus
   the trial journey 6/6. Agent tool sources and startup registration:
   `cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/an_mcp_tool_source_/) | test(/a_wyrd_tool_source_/) | test(/discovery::pg_tests::/)'`
   8/8. Server-side tools, KMS and operator secrets:
   `cargo nextest run --locked -p wyrd-server -P journey --run-ignored=all -E 'test(/verification::hosted::tools::pg_tests::/) | test(/^platform_admin_e2e::(stored_secrets|contacts)::/) | test(/^pg_operator_delivery::/) | test(/^pg_operator_connection_routes::/)'`
   41/44, then the renewal test passed after the fixture fix below
   (`-E 'test(/^pg_operator_connection_routes::/)'`, exit 0). The two
   remaining failures are `pg_operator_delivery::live_smoke_delivers_to_{slack,pagerduty}`,
   which need live credentials (`WYRD_LIVE_*`) and belong to the release smoke
   lane, not this task. `cargo test --locked -p wyrd-cli --test cli stored_secret -- --test-threads=1`
   1/1. Structure: `PermissionScope::Tool(ToolId)` and `Permission::tool_invoke`
   live in `crates/wyrd-spec/src/auth/{permission_scope,permission}.rs`;
   `wyrd-runtime/src/permission.rs` only re-exports; `ExternalMcp` holds
   `OperatorSecrets` and calls `open(tenant, &stored)` after the tenant read
   commits (`crates/wyrd/wyrd-server/src/mcp/external.rs`); boot keeps
   `register_mcp_cards` beside `build_kms` and `refuse_unopenable_secrets`;
   `WyrdTestServer::with_mcp_registrations` stays and `sealing_keyring` is gone.
   Diagnosis, renewal fixture. Symptom:
   `renewal_keeps_revocation_and_refuses_without_authority` panicked with
   `role operators_reader is corrupt`. Evidence: `wyrd_auth::authority` logged
   "a stored role binding is corrupt". Cause: the parent's fixture at
   `pg_operator_connection_routes.rs:314` raw-inserts an operation carrying
   `scope`, which the parent's `Operation` (`deny_unknown_fields`,
   `wyrd-spec/src/auth/access.rs`) rejects; the file is byte-identical to the
   parent's, so the parent fails alone (diagnostician report, by source, not
   executed). Fix site: that one fixture line, matching its siblings at 694
   and 722; no other raw insert carries `scope`. PASS.
3. **Tracking still uses Bifrost correctly.** Run existing real-server/SDK,
   HTTP/MCP and CLI journeys against repository Postgres and Bifrost. Parameters,
   metrics, hardware, associations and Run history remain readable; partial
   delivery retains accepted batches, retry does not duplicate observations, and
   terminal status does not falsely establish completeness. Run parent replay
   owner coverage and establish that accepted history survives restart while
   rejected rows remain rejected. Reuse existing coverage; add a focused case
   only if that cross-branch behavior is otherwise unproved. Evidence: starting commands passed on the merged tree:
   `wyrd-testing` `experiment_tracking::` 5/5, `wyrd-ai`
   `experiment_tracking::|authoring::` 23/23, `wyrd-cli` `experiment_journey`
   1/1, MCP trial journey (entry 2). `mise run test:bifrost:integration:redux`
   ran 1082 tests: 1081 passed, including the parent's Scribe replay, WAL and
   restart coverage; the one failure,
   `forge::production_routes::worker_selects_current_iceberg_files`, passed
   after the fix below when rerun by exact selector
   (`-p vala-bifrost-redux -P journey --run-ignored=all --test integration -E 'test(=forge::production_routes::worker_selects_current_iceberg_files)'`).
   The full lane was not repeated after that test-only edit. The five
   `FENCED_ONLY` constants are removed from
   `crates/vala/vala-bifrost-redux/src/tables/experiments.rs` and its test
   asserts each table is a built-in. No new case was added. Python and
   TypeScript experiment journeys were not run; the Rust SDK, server, MCP and
   CLI journeys cover the merged behavior.
   Diagnosis, forge. Symptom: `production_routes.rs:1790` expected Forge to
   hold every governed byte (governed 3221225472, forge 3221198362). Evidence:
   the snapshot showed `scribe_memory_used_bytes: 27110`. Cause: the parent's
   `EncoderContexts::restore` (`src/scribe/preprocess.rs`) keeps a `Metadata`
   lease for the idle Scribe's retained Arrow encoder until shutdown, by
   design; the parent never updated this test, so it fails on the parent
   alone (diagnostician report, by source, not executed). Fix site:
   `assert_rewrite_draws_on_shared_root`, its only caller being this test: the
   occupied check is now `forge + scribe == governed` and the released check
   expects Forge 0 and governed equal to Scribe's bytes. The other
   `occupy_root_for_test` users assert neither.
   Positive SQL-fenced recovery (TASK-003B-R1, FIND-TASK-003B-1, source commit
   `139229c04`): the embedded restart tests above skip the PostgreSQL fence, so
   `scribe::shards::tests::group_commit_crash_between_sync_and_fence_restores_nothing`
   (`crates/vala/vala-bifrost-redux/src/scribe/shards.rs:9210`) now continues
   past its acknowledged retry. It asserts the retry's three fences are durable
   under writer epoch 2 (`:9321`), reopens a third-epoch owner with control
   Postgres on the same WAL, replays, and asserts exactly three rows (`:9332`);
   the never-accepted first attempt still restores zero (`:9303`). The exact
   command in TASK-003B-R1 passed 1/1 with repository Postgres. Test-only; no
   production change. PASS.
4. **Parent behavior and projections survive.** Run affected auth/KMS/gateway
   regression journeys, including the committed recovery-contact path, and
   affected SDK authoring/verification tests. Migration application/idempotency,
   generated-output checks, authored Python exports/stubs and native TypeScript
   declarations pass. Record the disposable/retained migration determination;
   fresh database success is not retained-database upgrade proof. Evidence: `mise run test:sql` exit 0 (239
   passed, migration application and idempotency), `test:identity:journey`
   exit 0, `test:gateway:journey` exit 0; recovery contacts through
   `platform_admin_e2e::contacts::` (entry 2). Migration: ours'
   `20261121000000_experiment_hardware_rows.sql` sorted before the parent's
   `20261123000000`, so it was renamed to
   `20261123000001_experiment_hardware_rows.sql` with unchanged SQL.
   Determination: unpublished and disposable. It was introduced by local commit
   `e560d83992`, is on no remote branch, and was applied only to test
   fixtures. No retained database was inspected, reset or patched; a retained
   database that applied the old version needs its own decision, and fresh
   database success here is not upgrade proof. SDK journeys:
   `cargo nextest run --locked -p wyrd-rust-examples -P journey --run-ignored=all`
   9/9; Python (`with-test-postgres.sh`, `db:migrate:inner`,
   `uv run python -m pytest -q -m 'integration and not identity and not local_dev'`)
   over `cards/test_authoring_journey.py`, `test_readme_support_agent.py`,
   `test_docsite_quickstart.py`, `test_hosted_agent_tools.py`,
   `test_verify_in_real_time.py`: 38/39, then the README journey 1/1 after
   its judge fix; `tests/unit/cards/test_authoring.py` 17/17; TypeScript
   `pnpm exec vitest run` over `authoring`, `finance-release` (8/8) and
   `support-agent`, `verify-in-real-time`, `verifier-orchestration` (29/29).
   Mechanical deviations: the parent's test judges cited without this
   branch's citation contract, so `conftest.py`, `tests/support/assistant.ts`,
   `support-agent.test.ts`, `examples/tests/{finance_release,support_agent}.rs`
   now read the evidence view and cite by `reference` with a `quote` field;
   the two parent docs pages that said an uncited pass is always
   `inconclusive` now name `citations_required`; clippy `large_futures` on
   the merged `Desk::start_with` is fixed by boxing its deployment start
   (`sdks/wyrd-sdk-rust/tests/integration/verifier_orchestration.rs`, compiled
   by `lints`, tests not rerun). Generated outputs: `cargo hakari generate`
   and `verify`, `codegen:regen`, `docs:generate`; `verify/__init__.py` and
   `.pyi` both export `ToolSource` and `Trace`. Final checks, all exit 0:
   `fmt`, `lints`, `check:workspace-hack`, `check:deps`,
   `check:tenant-isolation`, `codegen:check`, `docs:check`, `py:format`,
   `py:lints`, `py:typecheck`, `ts:format`, `ts:lints`, `ts:typecheck`,
   `ts:napi:check`, `git diff --check`. Limitation: against the checkpoint,
   `git diff --cached --check` flags a blank line at EOF in nine files under
   `changes/active`; each is byte-identical to the parent's blob and was left
   as merged. PASS.

Run Cargo work sequentially. Existing focused starting commands, from repo root:

```bash
mise exec -- cargo nextest run --locked -p wyrd-skald-agent --test integration -E 'test(/^(loop_responses|session_conversion|session_journal)::/)'
mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(/auth::permission/)'
mise exec -- cargo nextest run --locked -p wyrd-runtime --lib -E 'test(/permission::/)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/^external::pg_tests::/) | test(/experiments::pg_tests::an_agent_records_and_reads_a_trial/)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E 'test(/^experiment_tracking::/)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^experiment_tracking::/) | test(/^authoring::/)'"
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo test --locked -p wyrd-cli --test cli experiment_journey -- --test-threads=1"
mise run test:bifrost:integration:redux
mise run test:sql
mise run test:identity:journey
mise run test:gateway:journey
```

Confirm the tests selected with nextest list and revalidate against the merged
`mise.toml`; record equivalent commands if an owner moved. Also select the actual
Agent tool-source, parent auth/contact, KMS and startup regression tests from
their owners; record their focused invocations rather than inventing test names.
Use existing `py:setup`, `ts:build` and `ts:build:testing` setup and the
Postgres-owning Python/TypeScript integration runners to execute the touched
authoring and verification journeys. Unit tests alone do not replace journeys.

Finish with `mise run fmt`, `lints`, `check:workspace-hack`, `check:deps`,
`check:tenant-isolation`, `codegen:check` and `docs:check`, plus affected Python
format/lint/type checks and TypeScript format/lint/type/native-declaration checks.
Run `git diff --check`. Preserve test assertions and required dependencies; do not
weaken a gate to make the merge pass. Do not run the aggregate `gate` or repeat
equivalent broad lanes without a concrete need.

Completion means the fixed parent and destination checkpoint are integrated,
the local merge commit exists, both ancestry checks pass, all required regression
proof is recorded, and TASK-004/TASK-005 have a verified baseline. Include final
task status and verification evidence in the local completion commit; a separate
evidence-only commit after the merge is permitted when needed to record the merge
SHA and ancestry results. Do not leave an unresolved merge or report an
uncommitted merge as complete. If verification fails, repair in-scope failures
before finalization; a material blocker is reported as incomplete, not success.

This edit prepares the task; merge execution starts when the caller directs
execution of TASK-003B. That execution includes the local commits described
above, without another commit-ownership question. It does not include a push,
database reset or further feature implementation.
