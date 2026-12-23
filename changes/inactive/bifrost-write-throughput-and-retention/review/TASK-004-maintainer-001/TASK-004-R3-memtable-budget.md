---
id: TASK-004-R3
kind: remediation
status: implemented
spec: SPEC-bifrost-write-throughput-and-retention
spec_revision: 7
requirements: [REQ-022, REQ-024, REQ-031, REQ-032, REQ-029]
depends_on: [TASK-004-R2]
parent_task: TASK-004
---

# Size the memtable from the shared memory root and defer freezes

## Authority and outcome

Maintainer-approved remediation of
[TASK-004](../../tasks/TASK-004-shared-wal-and-key-flush.md) under
[spec revision 7](../../spec.md) (amended REQ-022 and REQ-024, REQ-031,
REQ-032). Decisions, evidence and rejected alternatives:
[design/memtable-budget.md](../../design/memtable-budget.md). Enacted
authority: `architecture/bifrost-design.md` (Shards and hierarchical
ownership, the size-boundary table, Append, rotation, and staging, receipt
cleanup admission) and `benchmarks/README.md` (The case clock, Levels).

Outcome: 100 uniform tenants get memtable members near the hot target instead
of ~20 MB pressure flushes, so the double encode disappears. Afterwards the
maintainer can answer whether otlp-logs-tenants-c64 reaches 0.9× otlp-logs-c64
in steady state.

Interpretations recorded:

- "implement when revision is done" is the maintainer's approval of revision 7.
- A deferred key may exceed its 512 MiB size target before it freezes; it
  still publishes as the one direct-claim object, as production keys already
  could (`would_cross_rotation` is test-only).
- "When a persistence worker can take it" is realized as the existing
  frozen-bytes bound (two staging targets per persistence worker, at most half
  the pod limit), now a freeze bound instead of an admission refusal.
- Maintainer instruction: reuse existing tests; no new test files.

## Implementation

- `scribe/geometry.rs`: `ScribeGeometry::derived_memtable_budget_bytes(cap)`
  = max(2 GiB, cap / 2); `WAL_RETAINED_MEMTABLE_MULTIPLE` 4 → 1.
- `wyrd-server/src/config.rs`, `boot/mod.rs`:
  `WYRD_MAX_FILE_SIZE_IN_MEMORY` is optional; unset resolves from the Bifrost
  cap (`managed_memory_bytes`) at boot.
- `scribe/ingress.rs::refuse_at_memtable_budget`, `scribe/mod.rs::request_pressure_seal`:
  the budget counts Active + Immutable bytes. The pressure seal asks writable
  keys only for the overage not already frozen (see Diagnosis).
- `scribe/admission.rs`: the `unstaged` refusal is removed;
  `immutable_limit_bytes` now bounds freezing.
- `scribe/shards.rs`: `ShardOwner::defers_freeze` keeps a Size or Pressure
  selected key writable while pod frozen bytes + the key would pass
  `freeze_limit_bytes` (never when nothing is frozen); `flush_expired`
  re-drives size-due keys each tick so idle deferred keys still freeze.
  `memory.rs::immutable_bytes` became the one fallible production accessor
  (the test-only duplicate was removed).
- Benchmark clock: `Allowances::L1_WRITES` (240/180/180/300/180/20 = 1,100 s),
  `Level::case_timing(phases)`, `Category::allowances()`; the sweep supervisor
  and `narrow` take the category's envelope. `mise.toml` writes description
  updated.

## Scenarios and evidence

1. **Startup derives the budget and WAL cap (REQ-024, REQ-022).** A 4 GiB-cap
   pod resolves 2 GiB; a 90 GiB cap resolves 45 GiB budget and 45 GiB WAL;
   explicit settings override.
   Evidence: `geometry::tests::the_pod_memtable_budget_holds_four_hot_targets_and_sizes_the_wal_cap`
   (expectation updated 8 GiB → 2 GiB WAL; derivation asserts added) and
   `wyrd-server` `config::` tests (3 GiB cap → 2048 MiB budget/WAL; 90 GiB cap
   → 45 GiB; explicit widen → 4096 MiB WAL). PASS.
2. **Many keys at target together are not refused for unstaged bytes
   (REQ-031).** Evidence: `admission::tests::unstaged_backlog_at_its_bound_still_admits`
   (renamed, now asserts admission at the bound). The freeze gate itself has
   no dedicated test (maintainer: reuse existing tests); every existing key
   flush, staging, backpressure and budget journey passes with it in place.
   PASS with that limitation.
3. **Pressure flushes largest first and only as many as needed (REQ-024).**
   Evidence: journey `key_flush::memory_pressure_freezes_the_largest_keys_first`.
   Shared-root refusal reuses `resize_after_pressure_seal` →
   `request_pressure_seal` (unchanged path; `backpressure::` journeys). PASS.
4. **Restart replays deferred keys from WAL (REQ-031).** A deferred key is an
   ordinary writable key with its WAL pins; replay is the existing writable-key
   path. Evidence: existing `recovery::` and `staging::` journeys pass; none
   holds a key specifically deferred. PASS with that limitation.
5. **Writes cases run the 1,100 s clock; other categories keep 590 s
   (REQ-032).** Evidence: `tests::registered_cases_narrow_to_their_engine_declarations`
   (now asserts `Level::case_timing(category.allowances())` for every case),
   `tests::saved_sweeps_regenerate_their_summary_and_case_reports` (writes
   report shows `measurement | 180.0 | 180` and 60 s windows). Supervisor
   lifecycle tests now fake a 590 s category (Parquet point reads) since their
   timings pin that envelope. PASS.
6. **Closeout (REQ-029, REQ-032):** clean full `mise run benchmark:l1:bifrost-writes`,
   every case VALID, tenants ≥ 0.9× logs-c64, steady-state condition met.
   NOT RUN: needs a committed clean tree.

## Diagnosis

- **Symptom:** `key_flush::memory_pressure_freezes_the_largest_keys_first`
  failed: after the largest key froze, `pressure_3` also froze.
- **Evidence:** failing assertion at `key_flush.rs:400`, bucket
  `writable_bytes: 0, immutable_bytes: 662396`.
- **Cause:** freezing moves bytes Active → Immutable, both now counted, so the
  held total does not drop until persistence releases; each `check_age` tick
  re-requested the same release and froze one more writable key.
- **Fix site:** `ScribeImpl::request_pressure_seal`, the single victim
  selector for admission, root refusal and the tick: the budget request
  subtracts frozen bytes already in flight.

## Commands

```bash
mise exec -- cargo nextest run -p wyrd-testing --bin capacity             # 116 passed
mise exec -- cargo nextest run -p wyrd-testing --lib experiment           # 27 passed
mise exec -- cargo nextest run -p wyrd-server --lib -E 'test(/config::/)' # 86 passed
scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p vala-bifrost-redux --lib -E "test(/scribe::/)"'  # 460 passed
mise run test:bifrost:journey:scribe                                      # 67 passed, 1 skipped (512 MiB qualification excluded by lane)
mise run fmt && mise run lints                                            # clean
git diff --check                                                          # clean
```

TDD: VIOLATED for scenarios 1, 2 and 5 (production changes preceded the
updated expectations); NOT_APPLICABLE elsewhere (no new tests by instruction).

## Revision 8 addendum

- Standard pod shape: `release_server::SERVER_VCPUS` (16) and
  `SERVER_MEMORY_BYTES` (32 GiB, capped at host memory) set
  `WYRD_BIFROST_EFFECTIVE_CPU` and `WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES`
  on every bench server launch; `provisioned_vcpus` divides by at most 16.
- `--tenants <n>` on `benchmark:l1:bifrost-writes`, default 50
  (`DEFAULT_WRITE_TENANTS`), forwarded through `Category::valued` to the case
  and recorded in the `logs_tenants` fixture control. Evidence:
  `query::tests` tenant assertions (default and 7) in the capacity binary
  tests (116 passed); lints clean.

## Revision 9 addendum

- **Direct floor.** `ScribeStagingRuntime::publishes_directly` admits a frozen
  key of at least `target_object_bytes.div_ceil(4)`; smaller keys stage and
  merge. Proof: existing direct-claim tests in `staging_runtime::tests`.
- **Streaming publication.** Final objects (direct and merged) encode into
  `RemoteObjectSink` (`parquet_writer.rs`): 8 MiB multipart parts, at most 2
  in flight, SHA-256 while written, part buffers charged to Persistence
  memory, HEAD length check after `complete()`, abort on drop. Staged runs
  stay local (`ArtifactDestination::Local`). Removed: local object scratch,
  stage election and copy (`staging.rs` now holds publication manifests
  only), upload re-read, and Scribe's use of the output scratch volume.
  Interpretation: a failed or ambiguous completion fails the attempt and the
  claim retry rewrites the key (spec rev 9 wording corrected).
- **Restart.** Committed manifest → read-back of each row, replay, cleanup;
  absent → discard, claim resumes from staged runs or WAL; conflict → fail
  closed; other namespace files (older release copies, markers) removed.
  Proof: `persistence::tests::a_publication_committed_before_revision_tracking_recovers_at_revision_zero`
  (now also covers the absent discard) and
  `staging::tests::publication_manifest_recovers_rows_and_source_fence_fail_closed`
  (legacy file removal); `staging_runtime::pg_tests::a_claim_stranded_in_publishing_publishes_after_restart`
  now streams through the remote sink.
- Follow-up, not done: the `scribe-output-scratch` volume is still created by
  boot and named in `architecture/operations/README.md`; Scribe no longer
  writes to it. Removing it needs an operations-doc revision.

```bash
scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p vala-bifrost-redux --lib -E "test(/scribe::/) | test(/parquet::/)"'  # 475 passed
mise run test:bifrost:journey:scribe   # 67 passed, 1 skipped
mise run fmt && mise run lints         # clean
git diff --check                       # clean
```
