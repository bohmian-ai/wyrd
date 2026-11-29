---
id: TASK-004-R2
kind: remediation
status: implemented
spec: SPEC-bifrost-write-throughput-and-retention
spec_revision: 6
requirements: [REQ-030, REQ-014, REQ-016, REQ-017, REQ-021, REQ-029]
depends_on: [TASK-004-R1]
parent_task: TASK-004
---

# Fence each WAL group in one PostgreSQL transaction across its tenants

## Authority and outcome

Maintainer-approved remediation of
[TASK-004](../../tasks/TASK-004-shared-wal-and-key-flush.md) under
[spec revision 6](../../spec.md) (REQ-030 and the amended REQ-014, REQ-016,
REQ-017 and REQ-021). The decision, its evidence and rejected alternatives are
in [design/group-fence.md](../../design/group-fence.md). Enacted authority:
`architecture/bifrost-design.md` (Shards and hierarchical ownership; Append,
rotation, and staging) and `architecture/wyrd-security-posture.md` (the
Scribe group fence paragraph after the statement-tenant owners). Implement
through `$wyrd-implement`.

Outcome: a WAL group carrying many tenants acknowledges with the same
PostgreSQL cost as a group carrying one. Afterwards the maintainer can answer
whether 100-tenant uniform traffic now reaches at least 0.9× the single-key
rate, which closes the throughput objective that checkpoint 5 failed.

Excluded: moving receipts off the acknowledgement path, owner-pod routing,
concurrent per-tenant fences (measured and discarded), migrations, pool-size
or `test_before_acquire` changes, and any change to the append wire contract.

## Existing owner and missing behavior

- `ShardOwner::fence_group` in
  `crates/vala/vala-bifrost-redux/src/scribe/shards.rs` groups a WAL group's
  fences by tenant and calls `fence_tenant` once per tenant, serially. Each
  call loops on `commit_batch_control_fences`, which opens
  `postgres.tenant_conn(tenant)`, calls
  `vala_sql::queries::scribe_batch_commits::record`, commits, and on an
  ambiguous result calls `resolve` in a fresh tenant transaction.
  `accepted_earlier` tracks the partial-acceptance case that REQ-017 retained.
- `record`, `resolve` and `load` in
  `crates/vala/vala-sql/src/queries/scribe_batch_commits.rs` take
  `TenantConn`, insert `wyrd.current_tenant()` and refuse a fence whose tenant
  differs from the connection (`require_tenant`).
- Missing: one fence transaction for the whole group on the audited operator
  session, rows carrying each batch's own tenant explicitly, group-scope
  conflict re-offer, group-scope ambiguity resolution, and the removal of the
  now-unreachable partial-acceptance branch.

Approach (carried from the design): extend the existing fence owner and query
module rather than adding a parallel path. The group's fences go through
`OperatorPool`, as `newest_wal_fence`, the file_list writer and the receipt
cleaner already do, with the `// tenant-isolation:` declaration that
`check:tenant-isolation` requires. Each statement names `data_tenant_id`
explicitly; conflict loading keys on `(data_tenant_id, logical_table_fqn,
batch_id)`. Classification, retained-version comparison, the scheduler's
repeated-identity guard, poison on unavailable or contradictory authority, and
the WAL `fenced_lsn` and recovery paths keep their existing owners. Tenant-scoped
fence reads used elsewhere (retry lookups, receipt handoff) stay on
`TenantConn`. Private signatures, how the per-tenant variants are retired, and
fixtures are implementation choices.

Inputs: the synced group's `(ScribeBatchCommit, DateTime<Utc>)` fences built
by `batch_commit_fence` from authenticated `PreparedAppend`s. Outputs: one
per-batch resolution per waiter, consumed by the existing group settlement,
visibility publication and acknowledgement in `fence_group`.

## Tests

This rewrites the fence logic, so TDD is `NOT_APPLICABLE`. No new journey or
owner test is added; existing coverage is retargeted and outdated tests are
removed.

- Retargeted: `pg_scribe_batch_commits::pg_tests::one_statement_records_and_classifies_a_mixed_tenant_group`
  (was `..._a_tenant_group`). One operator transaction records a group spanning
  two tenants in one INSERT and one conflict read, each fence keeps its own
  classification, and a tenant-bound read of the other tenant's fence is
  `Absent`. Evidence: PASS.
- Deleted `a_later_tenant_fence_failure_after_an_earlier_commit_fails_closed`
  and its `refuse_fences_of` fixture (`scribe/shards.rs`): a group-atomic
  fence makes partial acceptance unreachable (REQ-017 as amended).
- Deleted `a_foreign_tenant_fence_is_refused` (`pg_scribe_batch_commits`): the
  `require_tenant` check it pinned is gone; RLS still refuses a foreign row on
  a tenant-bound transaction.
- Fixtures: the shard pg fixtures now set `fence_operator` beside
  `control_postgres`; `lifecycle::replay_restores_only_accepted_batches` and
  `lifecycle::restart_restores_accepted_rows_after_handed_off_receipts_are_deleted`
  injected fence failure by revoking `INSERT` from `wyrd_tenant`, which the
  fence no longer uses. Diagnosis — symptom: both journeys saw the refused
  append acknowledged (`lifecycle.rs:633`, "an unrecorded batch is never
  acknowledged"); cause: the fence writes through the operator session, so
  the role revoke no longer reaches it; fix site: the tests' injection, now a
  role-independent `BEFORE INSERT` trigger (`refuse_fence_inserts`). Other
  `wyrd_tenant` grant toggles on this table (`pg_github_delivery`,
  `pg_deferred_evidence`) revoke `SELECT` for tenant read paths and still pass.

Retained behavior (conflicts, version-held retries, ambiguous commits, poison,
recovery) stays covered by the existing tests below, unchanged apart from
signatures and fixtures, all PASS.

## Verification

- Exact focused commands for every test named or added, recorded by the
  implementer. Existing fence owner tests:
  `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cargo nextest run --locked -p vala-bifrost-redux --lib --features test-support -P journey --run-ignored=all --no-fail-fast -E "test(/fence|tenant|conflict|accepted_under|reconcil/) & test(/^scribe::/)"'`.
- Owner lanes: `test:bifrost` slices for `vala-bifrost-redux`, `vala-sql`
  `pg_scribe_batch_commits`, and the `wyrd-testing` `scribe` binary;
  `check:tenant-isolation`; `mise run fmt && mise run lints`;
  `git diff --check`.
- Wait list: the append path waits only on the WAL group sync and the one
  group fence commit (both sanctioned); record that no other PostgreSQL,
  Scribe, object-storage or Vault wait was added or moved.
- Closeout measurement (maintainer-run, last step): a full clean
  `mise run benchmark:l1:bifrost-writes` sweep, every case VALID, read with
  `capacity report` and compared with `capacity compare` against
  `20261129t170327902z-05e951243`, reported per `benchmarks/AGENTS.md`.
  Pass: otlp-logs-tenants-c64 rows/s is at least 0.9× otlp-logs-c64 rows/s in
  the same sweep; also report the skewed case (one big tenant plus 1,000 small
  tenants) and single-key otlp-logs-c64 against the record, and hold REQ-029's
  protections: no repeatable regression in the single-client (c1) cases, CPU
  efficiency or read protections against the record. Dirty, profiled or
  partial runs are diagnostic only.

## Evidence

- Implementation: `vala_sql::queries::scribe_batch_commits::{record, resolve,
  load, find}` name `data_tenant_id` explicitly and key fences by tenant,
  table and batch id; `require_tenant` removed. `ShardOwner::fence_group`
  builds one offered list for the whole group and calls `fence_batches`, which
  commits through `OperatorPool::begin_platform_audited` in
  `commit_batch_control_fences`; ambiguity resolves in a fresh operator
  transaction. `fence_operator: Option<OperatorPool>` is threaded from
  `PersistenceConfig::operator_pool` through `ScribeShardStartConfig`,
  `ShardOwner` and `VolumePart`; WAL replay keeps `control_postgres`.
- Commands (all through
  `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && …'`):
  - `cargo nextest run --locked -p vala-bifrost-redux --lib --features test-support -P journey --run-ignored=all --no-fail-fast -E "test(/^scribe::/)"`: 460 passed.
  - `cargo nextest run --locked -p vala-sql --test integration --run-ignored=all --no-fail-fast -E "test(/scribe_batch_commits|stream_identity/)"`: 13 passed.
  - `cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all --no-fail-fast`: 66 passed, 2 failed before the injection fix; `-E "test(/^lifecycle::/)"` after it: 17 passed.
  - `cargo nextest run --locked -p wyrd-server --test integration -P journey --run-ignored=all --no-fail-fast -E "test(/a_recorded_outcome_outlives_its_retry_receipts|accepted_evidence_outlives_its_retry_receipt/)"`: 2 passed.
  - `mise run fmt`, `mise run lints` (exit 0), `cargo clippy --locked -p wyrd-testing --tests -- -D warnings`, `mise run check:tenant-isolation` (passed), `git diff --check` (clean).
- Wait list: the append path still waits only on the WAL group sync and one
  group fence commit (both sanctioned). The fence's connection moved from the
  Vala tenant pool to the operator pool; no wait was added.
- Closeout sweep: `mise run benchmark:l1:bifrost-writes` at `36d230051`,
  clean, all 12 cases VALID; record
  `20261129t213518488z-36d230051` (committed on `benchmark-records`).
  `capacity compare` against `20261129t170327902z-05e951243` refuses L1
  records ("schema_version is missing"), so the comparison is not available.
  The summary tables give these rows/s:
  - otlp-logs-tenants-c64 258665.9 vs otlp-logs-c64 374286.0 = 0.69×.
    **Pass bar: FAIL** (needs 0.9×). Checkpoint 5 was 173073.4 vs 338611.5,
    or 0.51×.
  - otlp-logs-skewed-c64: 248644.2 (was 177741.0).
  - c1 cases: otlp-logs-c1 31225.9 (was 30892.7) and otlp-logs-tenants-c1
    23247.7 (was 21900.3). No regression.
  - native-write-tables-c64: 3050791.6 (was 2902491.6).
- `capacity report`, tenants-c64 vs logs-c64. The fence gap is closed: group
  fence p50 is about 2.92 ms vs 3.28 ms, and phase_visibility p50 is 5.89 ms
  vs 5.49 ms. The residual gap is before the fence:
  - group sync stage p50: about 33.2 ms vs 18.1 ms.
  - phase_shard_wait p50: 31.7 ms vs 16.0 ms.
  - pressure flushes: median 317 vs 0, with members_per_flush 1.647 vs 1.
  - stage_syncs: 1937 vs 184.
  - staged backlog: 525 MiB vs 0.137 MiB.
  - convert p50: about 7.07 ms vs 4.73 ms.
- Status: the implementation is verified. REQ-030's throughput outcome is
  FAIL, which leaves the 0.9× objective open.
