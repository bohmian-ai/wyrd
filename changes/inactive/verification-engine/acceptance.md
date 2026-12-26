# Verification engine proof guide

**Eight proposed tasks** · [Approved revision 7](spec.md)

Start with the [initiative roadmap](../../initiatives/verification-engine/roadmap.md).
The original tasks below remain reference material during redesign.
The [updated benchmark decision](../../initiatives/verification-engine/design.md#required-benchmarks)
replaces the original baseline instructions for successor packets.

1. [Establish the two baselines](tasks/TASK-001-baseline-harness.md)
2. [Extract the standalone engine](tasks/TASK-002-standalone-engine.md)
3. [Encode incremental history and serve direct calls](tasks/TASK-003-history-and-direct.md)
4. [Admit, select and recover queued work](tasks/TASK-004-admission-and-recovery.md)
5. [Settle and publish the winner](tasks/TASK-005-settlement-and-publication.md)
6. [Authorize reads, select groups and deliver PR updates](tasks/TASK-006-reads-groups-and-github.md)
7. [Retire eligible queue rows and preserve evidence](tasks/TASK-007-queue-retirement.md)
8. [Qualify the integrated build on a fresh installation](tasks/TASK-008-integrated-acceptance.md)

## Before TASK-001

Follow the [agreed delivery model](../../initiatives/verification-engine/design.md#integration-activation-and-release).
Use the combined worktree for source preparation and integration checks.
Deliver prerequisites and verification slices through separate PRs from
current `main`. Recheck the actual merged inputs before depending on them.

Reconcile Cargo features with the merged sources. If Oracle and ingest
have removed `bench-support`, keep `wyrd-server-bifrost/bench` for its
local catalog accessor, remove the forwarding edge to Oracle and the
stale feature request in `wyrd-testing`. Align the split WAL and commit
loop gates, lint, test and build measurement commands with those removals.
Preserve benchmark instrumentation and the lean dependency graph. Check
the locked graph and build the benchmark binaries.

```sh
mise exec -- cargo tree --locked -p wyrd-server -p wyrd-capacity --features bench
mise run bench:build
```

A case listing cannot prove either executable builds.

Recheck the [owner paths and selectors](#starting-control-selections)
and obtain readiness review on the merged packet before engine work.
Use this combined source for VE-30. Do not merge either upstream change
into the VE-26 test-only baseline.

## Working in short checkpoints

Start with the first unproven outcome whose inputs exist. Aim to finish
a task in 30 minutes of active work when possible. For larger changes
use one numbered scenario, subheading or distinct case as the next
checkpoint. For example, in 005 show that a stale acknowledgement leaves
the newer version pending before moving to page scheduling. Continue from
that observation. Keep the task open until all its required cases pass.
Builds and matched measurements may take longer.

Record the focused evidence and next missing observation in the scenario.
For review, trace the changed behavior to the approved requirement and
its observation. Reopen prior evidence only if relevant inputs changed
or new evidence contradicts it.

## Using the packet

Each task consumes its predecessor’s actual output. Keep intermediate
builds isolated and buildable with one active writer per execution and no
production switch, alias or dual write. Port direct recording in 003,
queued work in 004–005 and the remaining consumers in 006. Remove displaced
owners as their consumers move. No pre-release data is carried forward.
Use isolated stores for the original benchmark, the pre-extraction source
and the final engine. Compare behavior and measurements across runs.

Under `crates/wyrd/` the path abbreviations are `server/` for
`wyrd-server/src/`, `runtime/` for `wyrd-server-verification/src/`,
`outbox/` for `wyrd-server-outbox/src/`, `sql/` for `wyrd-sql/` and
`testing/` for `wyrd-testing/`. `integration/` means
`testing/tests/server_verification/`. GitHub journeys are in
`testing/tests/server_registry/`. Vala packages live in `crates/vala/`.

- Before changing production code, identify the required behavior and the
  regression its check catches. Reuse a test that already fails for that
  regression. If it would still pass, extend it at the owning boundary.
  Add a separate test only for a distinct gap that needs its own setup
  or trigger. Keep [VE-25](spec.md#proving-improvement) test-first.
- A checkpoint can use an existing assertion, measurement or source
  inspection for structural claims. Keep runtime proof for behavior.
  Run shared checks once at their owner. At a caller, verify only what
  its own wiring, permissions or response can break. Avoid multiplying
  cases across hosts, languages and faults unless the contract requires it.
- Record the source, assertion location, focused command and result once.
  Reference that evidence wherever it applies. Preserve existing coverage
  when replacing an obsolete format or trigger. Setup failures and empty
  filters are not evidence.
- Follow [TESTING.md](../../../TESTING.md#named-tests) and
  [implementation execution](../../implementation-execution.md#focused-verification).
  Confirm exact names after writing or moving tests. Run Cargo work
  serially. Use `mise run build:server` for the real server and its SPA
  prerequisite. Use the repository Postgres wrapper below for focused
  database tests with the owner lane’s migrations and features. Keep
  server and PostgreSQL fixtures out of the standalone suite.

## Task verification scope

For every task, fix and task review, run only checks that exercise a
changed behavior, affected caller or required measurement in that task.
Use the smallest exact selection that proves it. This includes TASK-008.
Full repository runs, gate shards, family suites and unfiltered journey
lanes are forbidden before [closeout](#closeout). Check what a wrapper
runs before using it. A broad dependency is still a broad run.

- Select exact cases from the [control commands](#starting-control-selections).
  Keep only affected terms in a filter. Combine related cases on the same
  target when all apply. Confirm the expected tests ran. Use `dev:test`
  for library filters and `dev:journey` for server filters through mise.
- Scope format and lint to changed packages and targets. For Rust use
  `mise exec -- cargo fmt -p <package> -- --check` and, for libraries,
  `mise run dev:lint -- <package>`. Run dependency, tenant or generated
  contract checks only when that boundary changes. Inspect the diff and
  run `mise exec -- git diff --check`.
- Reuse passing results while their inputs are unchanged. At handoff run
  only outstanding affected checks. If a required assertion cannot run
  in isolation, preserve its real setup and narrow the selection or
  record the gap. Never substitute a full run or drop the assertion.

## Closeout

Only final change review after TASK-008 runs `mise run gate` once on the
integrated candidate. Check its coverage in `mise.toml` and run only
required journeys outside the aggregate separately. Do not repeat covered
lanes. Keep the approved VE-26 benchmark pair in 008 and the VE-30 build
measurements in 001, 002 and 008.

## Read and wait observations

For each changed read use [VE-20](spec.md#ve-20--read-and-wait-budgets).
Install `crates/shared/wyrd-dev-fixtures/src/statements.rs`’s `StatementCapture` with the real
handler or worker span prefixes before startup. Warm the path, prove a
known lookup and Gate dispatch register, reset, then compare exact
nonempty IDs and values at 1 and 50. Count SQL, tenant bindings, Bifrost
submissions, waves and client requests at their actual sources. Keep the probe active
through the response so a late extra lookup cannot escape the count.
Capture claim SQL before per-item spans and stop before later renewal.
Keep unchanged authorization, target, selector, approval, File and dispatch
work visible separately. Use large seeded EXPLAIN plans, actual partitions
and scan bytes to catch a sort, scan or per-row lookup. Record each added
or moved PostgreSQL, Scribe, object storage or Vault wait and its authority.

## Historical evidence

The [December review](review/acceptance-dec16-r5/verdict.md) concerned
revision 4 at `d7d81b501930508cdf38680e3ef962417d508d2a`. Its test-only
diff digest was `7b4ac660f79ad4a1c77f421de1e23a2217172e018bb2c0ab06b63afb1f2dfabc`.
The prior record reported 22 controls passing after a provider expectation
correction and four added probes exposing gaps. Neither those four test
bodies nor the correction transferred with the packet. The old results
give no revision 7 execution evidence or clean benchmark commit.

## Starting control selections

Choose only the cases needed for the current change. These are existing
tests, not a checklist or a request to add parallel tests. Verify targets
and flags after the merge.
Only the test-only L1 harness is based on `d7d81b501`.

### C1

Routine inventory and direct objective in `wyrd-capacity/src/bin/capacity/{cases,verification/mod}.rs`. The prior extra probe found zero routine direct single-step cases. Exercise the selected declarations and actual dispatch in 001.

```sh
mise exec -- cargo nextest run --locked -p wyrd-capacity --bin capacity -E 'test(=cases::tests::categories_resolve_their_routine_sweeps) or test(=verification::tests::level_one_declares_direct_sweep_and_strict_objective)'
```

### C2

Workload and admission refusal controls in `verification/run.rs` under the same binary. Its provider expectation still says `code_run`. In 001 verify the actual `wyrd_tool` envelope and nested `code.run` selection without changing the emitter.

```sh
mise exec -- cargo nextest run --locked -p wyrd-capacity --bin capacity -E 'test(=verification::run::tests::canonical_workload_requires_all_three_checks) or test(=verification::run::tests::tallies_separate_declared_admission_refusals)'
```

### B1

Registered schemas in `bifrost-storage/src/tables/tests.rs`. The prior inventory found six physical destinations. Recheck four at the completed consumer move in 006, including approvals and evidence.

```sh
mise exec -- cargo nextest run --locked -p bifrost-storage --lib -E 'test(=tables::tests::verification_tables_match_their_approved_schemas)'
```

### Q1

Stale lease fencing in `sql/tests/integration/pg_verifier_executions.rs`. The prior scheduled-root probe stopped at the missing renamed relation. Compare the actual accepted input digest in 004, since a length check could accept arbitrary bytes.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-sql --test integration --test-threads=1 -E 'test(=pg_verifier_executions::reclaimed_lease_fences_the_stale_token)'
```

### W1

Coalescing and terminal choice in `runtime/state.rs`. The prior forced flush saw the first producer again in the second write. Preserve ordered differences and compare decoded occurrences, including repeated bodies within one batch.

```sh
mise exec -- cargo nextest run --locked -p wyrd-server-verification --lib -E 'test(=state::tests::held_changes_coalesce_into_the_next_revision) or test(=state::tests::duplicate_selections_share_one_result)'
```

### S1

Direct judgment and keyed enqueue use different HTTP paths. Select the path under change.

```sh
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_verification 'test(=pg_verification_routes::direct_execution_judges_inline_without_enqueueing)'
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_verification 'test(=pg_verification_routes::enqueued_executions_replay_conflict_and_read_back)'
```

### S2

Batched origin admission and PR refusal.

```sh
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_verification 'test(=pg_verification_groups::queued_origins_share_batched_admission)'
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_registry 'test(=pg_github_pull_requests::revoked_accountable_principal_settles_a_durable_refusal)'
```

### S3

Selected batch recovery and exact File descriptors.

```sh
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_verification 'test(=pg_durable_verifier_work::batched_checkpoints_recover_exactly_the_accepted_batch) or test(=pg_durable_verifier_work::publications_recover_exact_descriptors_from_run_state)'
```

### S4

Terminal custody, reclaim and cancellation. Preserve each trigger as the settlement protocol changes.

```sh
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_verification 'test(=pg_verification_runtime::completion_waits_for_the_durable_result) or test(=pg_verification_runtime::reclaimed_attempt_after_a_failed_settlement_redelivers_the_selected_result)'
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_verification 'test(=pg_verification_runtime::cancellation_and_deadline_settle_without_a_verdict)'
```

### S5

Group handoff and GitHub delivery after cancellation or cleanup.

```sh
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_verification 'test(=pg_verification_groups::pending_groups_debounce_and_stop_after_handoff)'
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_registry 'test(=pg_github_delivery::cancelling_a_waiting_execution_completes_its_check_cancelled) or test(=pg_github_delivery::a_delivered_execution_reads_the_same_after_queue_cleanup)'
```

### S6

Use the existing Verify, Drift and Home journeys for 006. They own the
typed responses, query budgets and plan checks. Preserve the observations
when replacing the checkpoint fixtures. The selectors below are for the
current split targets.

```sh
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_verification 'test(=pg_verify_search::verify_search_summary_values_and_progressive_reads) or test(=pg_verify_search::verify_statements_bound_every_scan_and_sort)'
NEXTEST_TEST_THREADS=1 mise run dev:journey -- server_registry 'test(=pg_analytics::home_outcomes_count_each_execution_by_its_winning_result)'
```
