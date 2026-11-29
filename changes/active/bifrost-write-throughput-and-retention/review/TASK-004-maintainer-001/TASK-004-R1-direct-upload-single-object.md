---
id: TASK-004-R1
kind: remediation
status: proposed
spec: SPEC-bifrost-write-throughput-and-retention
spec_revision: 5
requirements: [REQ-014, REQ-015, REQ-016, REQ-017, REQ-018, REQ-019, REQ-021, REQ-022, REQ-023, REQ-024, REQ-025, REQ-026, REQ-027, REQ-028, REQ-029]
depends_on: []
parent_task: TASK-004
remediates: [FIND-TASK-004-M1, FIND-TASK-004-M2]
---

# Publish one sorted final object per direct claim and close TASK-004

## Authority and outcome

A maintainer-initiated remediation of
[TASK-004](../../tasks/TASK-004-shared-wal-and-key-flush.md) against
[spec revision 5](../../spec.md). Two read-only Codex diagnosticians agreed
on the findings below; no independent task review produced this task.
Implement through `$wyrd-implement`.

A caller's target-size frozen key publishes as exactly one globally sorted
final object, with its Variant layout chosen before writing, without a local
run or merge. Then resolve the remaining repetition-drift evidence and close
TASK-004's checkpoint 5 against like-for-like measurements. REQ-025 governs
the direct correction; checkpoint 5 closes the parent task's obligations
REQ-014–019 and REQ-021–029 without reopening their implementation scope.

The maintainer's approval of this task approves the wording corrections below.
Make them first during implementation:

- Leave REQ-025's “without a local run or merge” unchanged.
- Add the exception “a direct claim publishes exactly one object” to the
  Scribe hot-object boundary in `architecture/bifrost-design.md:909`.
- State the same in TASK-004's direct-upload scenario, near line 602.

Design references: `architecture/bifrost-design.md:608` (final-object layout
sampling), `:909` (object boundary), `:1035` (direct publication), and `:1077`
(direct claims and ordered encoding); TASK-004 scenario C, checkpoint 5 and
its “Precondition diagnosis”, and “Runners”.

## Findings and correction boundary

**FIND-TASK-004-M1 — Direct upload publishes staging output.**
`scribe/staging_runtime.rs:1023::encode_direct` calls the staging encoder
`parquet_writer.rs:249::encode_batch`.
`ParquetBatchEncoder::encode` (`:356`) seals one artifact per `file_candidates`
candidate (`:54`, `FILE_CANDIDATE_TARGET_ROWS` at `:40`, 102,400 rows).
A target-size key therefore publishes many small objects. Each candidate is
sorted only within itself; removing the seals alone would produce one
unsorted object.

The encoder uses `VariantPlan::Staged` (`parquet_writer.rs:640`), so the direct
path has no final Variant sample, residual-share metric or layout-cache
install. This violates the final-object rule at
`architecture/bifrost-design.md:608`: “Each final hot object's layout is chosen
before its writer opens, from one seeded, stratified sample of the claim”.
Routing through scratch runs and `ClaimAssembler::encode` is rejected: that
introduces the local run and merge REQ-025 forbids, and
`encode_ordered_claim` (`parquet_writer.rs:310`) can still roll multiple objects.

The existing journey uses `DIRECT_ROWS = 65_536`, below one candidate, never
counts published objects, sorts readback values itself and has no Variant
column. It therefore misses object count, physical order and final layout.
The observed checkpoint 5 sweep failed with `native-write-c64` INVALID and
server exit 70. The exact exit-70 chain is unproven because no server log is
available. A direct backlog exceeding the shutdown drain is plausible, not
established.

**FIND-TASK-004-M2 — Repetition drift / closeout.** The initial cause and
10 s dwell fix are already recorded in TASK-004 checkpoint 5's “Precondition
diagnosis” (commits `2727ed927`, `64b7f8b25`). In the full sweep after that fix,
`native-write-c1` r3/r1 was 1.81 and `otlp-logs-tenants-c64` was 1.26.
`native-write-c1` is a single key that always takes the direct path and was
stable before direct upload existed (`1e3cacc89`). The direct-upload defect is
the likely cause of this remaining drift, but that link is not proven.

All Scribe source paths below are under
`crates/vala/vala-bifrost-redux/src/scribe/`. Reuse the existing direct claim,
encoding, sampling, layout-cache and publication owners. Inputs are the key's
frozen Arrow batches and existing claim identity, binding and physical layout.
The output is one sealed final artifact and its learned layout; the existing
publisher consumes the artifact, and the process layout cache receives the
learned layout through the same install call assembly uses.

## Part 1 — Direct upload publishes one sorted final object

The memtable remains unsorted Arrow appends. Sort the direct path once at
flush (InfluxDB 3 / Doris pattern). Small keys retain the staged path's sorted
runs followed by merge (ClickHouse pattern).

For a key frozen at >= 512 MiB raw Arrow:

1. Pick the final Variant layout from a seeded sample of the frozen batches.
2. Compute one sort order over the whole key, using only sort-key columns.
3. Gather payload in that order in bounded chunks of about 100k rows.
4. Write every chunk into one `VariantPlan::Final` writer that never rolls;
   seal once.
5. Install the learned layout and publish through the existing publisher.

Keep direct selection (`staging_runtime.rs:948::publishes_directly`), direct
claim formation, WAL custody and predecessor ordering unchanged. Reuse
`ClaimPublisher::publish` and `RollingArtifactWriter` with `VariantPlan::Final`:
128 MiB row groups, shredding, sealing, footer inspection, checksums and metrics
remain unchanged. Reuse assembly's `resources.variant_layouts().install(...)`
call (`staging_runtime.rs:895`).

Extend the existing owners with these small changes:

- Split `prepare_sorted_candidate` (`parquet_writer.rs:420`) into ordering a
  row range and gathering one slice of that order. The staged path calls both
  per candidate exactly as today. The direct path orders the whole key once
  and gathers chunk by chunk. Reserve memory as today: sort-key bytes plus
  position bytes per row plus one output chunk.
- Let `ClaimVariantSample` (`claim_sample.rs`, including `scan` and
  `run_reader`) read in-memory frozen batches as well as staged-run files.
  Frozen batches are already charged to the memtable budget, so sampling them
  reserves nothing extra.
- Give `ArtifactPlan` (`parquet_writer.rs:272`) a named never-roll target,
  `SINGLE_OBJECT`, used by the direct path. One object is safe: a freeze
  overshoots the 512 MiB target by at most one request (64 MiB expanded), so
  the file is about 600 MiB raw and smaller encoded.

No new publisher, writer or sort algorithm; no local runs or merge.

### Ordered proof for REQ-025 / FIND-TASK-004-M1

Write each test first and observe RED for the expected reason before its
production change. Record its actual exact selector before RED; new owner-test
names are left to implementation.

1. **Owner test — object count and order.** In the direct encoding owner,
   freeze one key containing 2 × 65,536 rows with interleaving timestamps and
   set the target to its raw size. Expect exactly one artifact, every row and
   physical sort order. Today this produces two artifacts. This focused owner
   test proves physical ordering without the journey's sorting readback helper.
2. **Owner test — Variant layout.** Give a cold key a consistent Variant
   shape. Expect the final object to be shredded. Today it is canonical.
   Keep this focused proof with the direct encoding owner and existing sampler.
3. **Journey — one published object without a local run.** Extend
   `crates/wyrd/wyrd-testing/tests/bifrost/scribe/staging.rs:483::a_target_size_key_publishes_without_a_local_run`.
   Raise its row count above 102,400 and assert one published object through
   the existing SDK → WyrdTestServer + repository Postgres → SDK journey.
   The current multi-candidate direct encoder supplies RED for object count.

### Verification

Run the three tests by exact selector. For the new owner tests, record their
actual qualified names using TASK-004's focused nextest convention:

```sh
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=<actual-qualified-test-name>)'
```

Use the parent's `scripts/postgres/with-test-postgres.sh` wrapper for
dependency-backed focused tests. The existing journey's exact command is:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all -E 'test(=staging::a_target_size_key_publishes_without_a_local_run)'
```

Run Cargo-backed checks sequentially, following TASK-004's Runners:

```sh
mise run test:bifrost:integration:redux
mise run test:bifrost:journey:scribe
mise run fmt
mise run lints
mise run check:deps
git diff --check
```

## Part 2 — Retention / drift, then close TASK-004

FIND-TASK-004-M2; checkpoint 5 closure of the parent obligations. Keep the
10 s dwell from `64b7f8b25`. Do not tune dwell again. Execute in this order:

1. Land Part 1.
2. Re-run the two existing cases:

   ```sh
   mise run benchmark:l1:bifrost-writes -- --cases native-write-c1
   mise run benchmark:l1:bifrost-writes -- --cases otlp-logs-tenants-c64
   ```

   Sample `/benchmark/snapshot` every 2 s as in TASK-004's precondition
   diagnosis. Check r3/r1, published files per repetition and exit status.
   If either case still drifts, diagnose from that trace using
   Symptom/Evidence/Cause/Fix site and return to the maintainer before changing
   anything.
3. Re-run baseline A at `765d5e140` with `64b7f8b25` applied, from a clean
   worktree. The existing A records used 30 s dwell and are not like-for-like.
   Use the same settings and host and the parent's sequential sweep commands:

   ```sh
   WYRD_SCRIBE_SHARD_COUNT=8 mise run benchmark:l1:bifrost-writes
   WYRD_SCRIBE_SHARD_COUNT=1 mise run benchmark:l1:bifrost-writes
   ```

4. Run checkpoint 5's full clean writes sweep exactly as TASK-004 checkpoint 5
   and Runners specify, as the last required execution step:

   ```sh
   mise run benchmark:l1:bifrost-writes
   ```

   Record the qualification settings. Every case must be VALID. Do not
   substitute `--allow-dirty`, partial coverage or profiling for this run.

Record checkpoint 5 evidence in place in TASK-004 according to its existing
text: compare with the newest matching experiment/host record in
`benchmarks/history/`; record the effect of tenant/table shape and remaining
uniform-key cost without a new threshold; retain improvement beyond observed
variation and single-client, CPU and read regression protections. VALID alone
does not prove improvement. Mixed or inconclusive evidence leaves performance
pending. Recording and reviewing evidence may follow the sweep.

Reconcile TASK-004's acceptance list. Finish with the `$wyrd-implement` status
for both TASK-004 and TASK-004-R1: IMPLEMENTED, BLOCKED or
SPEC_REVISION_REQUIRED, reporting TDD separately. Independent task review stays
maintainer-initiated; this task does not run it.

## Exclusions

No change to memtable structure, staged path, publisher, writer properties,
WAL, dwell beyond keeping 10 s, case clock or public settings. No migrations,
new benchmarks or push.
