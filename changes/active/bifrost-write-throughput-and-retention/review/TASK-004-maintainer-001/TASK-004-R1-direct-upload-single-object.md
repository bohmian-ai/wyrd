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

   *Evidence:* `scribe::staging_runtime::tests::a_direct_claim_publishes_one_globally_sorted_object`
   (`staging_runtime.rs`; batches of odd then even event times, target equal
   to the generation's raw bytes). RED (commit `9a68756ed`): `a direct claim
   publishes exactly one object`, left 2, right 1. GREEN after `7d2dc8332`:
   one object whose event times read back in file order as `0..131_072`.
2. **Owner test — Variant layout.** Give a cold key a consistent Variant
   shape. Expect the final object to be shredded. Today it is canonical.
   Keep this focused proof with the direct encoding owner and existing sampler.

   *Evidence:* `scribe::staging_runtime::tests::a_direct_claim_shreds_its_object_with_a_sampled_layout`
   (2,000 canonical rows of `{"status":n,"route":"api"}`, empty layout
   cache). RED (`9a68756ed`): `the final object is shredded with the claim's
   sampled layout`. GREEN after `7d2dc8332`: the object's `v` storage has
   `typed_value`, and the process layout cache holds the learned layout for
   the table (the install at `encode_direct`).
3. **Journey — one published object without a local run.** Extend
   `crates/wyrd/wyrd-testing/tests/bifrost/scribe/staging.rs:483::a_target_size_key_publishes_without_a_local_run`.
   Raise its row count above 102,400 and assert one published object through
   the existing SDK → WyrdTestServer + repository Postgres → SDK journey.
   The current multi-candidate direct encoder supplies RED for object count.

   *Evidence:* the journey now writes 131,072 rows in two requests (32,768,
   then 98,304) under a test-specific 16 MiB target (`ONE_OBJECT_TARGET_BYTES`),
   so the key freezes once, on the second request, holding two stored batches
   that span two encoder candidates. It asserts no staged run names the table at
   the paused commit, `objects.len() == 1` and that object's row count.
   The shared `DIRECT_TARGET_BYTES`/`DIRECT_ROWS` remain for the other direct
   case. RED (`9a68756ed`): `a direct claim publishes exactly one object`,
   left 2, right 1, after the no-local-run assertion passed. GREEN after
   `7d2dc8332` (2.96 s).

   *Diagnosis (fixture, before RED):*
   - **Symptom:** the first sizing (65,536 + 65,536 rows, 1 MiB target) and
     then 32,768 + 98,304 rows at 1 MiB failed at the second append with
     `IngestBusy`.
   - **Evidence:** with `WYRD_LOG=info,vala_bifrost_redux=debug`, the first
     request already froze generation 1 and entered `encode_direct`, and
     `bifrost_scribe_rejections_total{reason="unstaged"}` counted the refusals.
     The identity trace shows `sub_principal_id` and `act_principal_id` at
     1,310,724 bytes each for 32,768 rows.
   - **Cause:** the stamped managed columns make one 32,768-row request retain
     about 7.6 MB, above the 1 MiB target. Its paused publication then held
     immutable bytes at the unstaged bound (`admission.rs:143`), so the
     second request was refused.
   - **Fix site:** this test's geometry only. A read-only Codex
     diagnostician, given the command, trace and diff, reached the same cause
     and fix site, and recommended asserting the object count before indexing
     it. Both were applied.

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

Exact selectors used:

```sh
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=scribe::staging_runtime::tests::a_direct_claim_publishes_one_globally_sorted_object) | test(=scribe::staging_runtime::tests::a_direct_claim_shreds_its_object_with_a_sampled_layout)'
```

Both owner tests need a Tokio runtime for the lazy publisher pool, so they are
`#[tokio::test]`. They need no Postgres, so they run without the wrapper.

Run Cargo-backed checks sequentially, following TASK-004's Runners:

```sh
mise run test:bifrost:integration:redux
mise run test:bifrost:journey:scribe
mise run fmt
mise run lints
mise run check:deps
git diff --check
```

*Evidence (after `7d2dc8332`, sequentially):*
- `test:bifrost:integration:redux`: 1101/1101 passed.
- `test:bifrost:journey:scribe`: 67 passed, 1 skipped.
- `lints`, `check:deps` and `git diff --check`: clean.
- `fmt`: no changes.

*Reuse:*
- `prepare_sorted_candidate` is now `sort_order` plus `gather`. The staged
  path calls both once per candidate with the same lease as before.
- `encode_single_object` orders the whole generation once and gathers
  `FILE_CANDIDATE_TARGET_ROWS` chunks. One lease covers sort-key bytes,
  4 + 16 position bytes per row and one chunk's share of the output bytes.
  Each chunk is written into one `RollingArtifactWriter` with
  `VariantPlan::Final` and `ArtifactPlan::SINGLE_OBJECT`.
- A generation shredded in a layout other than the sampled one is
  reconstructed with the existing `schema::logical_batch` before the writer
  shreds it, as the claim merge does. The writer itself is unchanged.
- `ClaimVariantSample::frozen` visits frozen batches in place without a
  reservation.
- The layout-cache install is assembly's call.
- The publisher, direct selection, claim formation, WAL custody, staged path
  and memtable are untouched.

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
   *Evidence (HEAD `78da629d1`, clean tree, all VALID, exit 0):*

   | Case | Record | rows/s per repetition | r3/r1 |
   |---|---|---|---|
   | `otlp-logs-tenants-c64` | 20261129t152850434z | 188,092, 187,747, 196,229 | 1.04 |
   | `native-write-c1` | 20261129t152535878z | 755,546, 845,085, 1,009,785 | 1.34 |
   | `native-write-c1` (repeat) | 20261129t153148959z | 909,901, 1,021,250, 1,009,686 | 1.11 |

   In the c1 trace, each size freeze publishes one object (one per freeze,
   zero staged bytes, persistence queue <= 1). The tenants case no longer
   drifts.

   *Diagnosis (native-write-c1), returned to the maintainer before any change:*
   - **Symptom:** the per-repetition rows/s of `native-write-c1` differ:
     1.34 and then 1.11. Only the first run rises monotonically.
   - **Evidence:**
     - In both 2 s snapshot traces, ingest tracks mean WAL fsync. Slow
       windows run at about 400 krows/s with 18–24 ms fsync; fast windows run
       at about 1.1–1.2M rows/s with about 5 ms.
     - The capacity reports agree. In run 1, the native-request WAL-sync
       phase falls from 11.09 to 9.64 to 7.52 ms, and shard wait from 3.13 to
       2.51 to 1.43 ms. In run 2, physical WAL fsync is 7.93, 6.72 and
       6.68 ms. Neither run has busy retries or pressure freezes.
     - Earlier c1 records, before and after direct upload, already spread
       from 0.82 to 1.38 in r3/r1: 20261127t181019840z 0.82,
       20261128t053859033z 1.38, 20261128t061730763z 0.95,
       20261128t072916976z 0.85, 20261128t080607029z 1.01. So the premise
       that c1 was stable before direct upload does not hold.
   - **Cause:** a single closed-loop client (`query/run.rs:436`) waits on
     every append's WAL `sync_data` (`wal.rs:1913`), so its rows/s follows
     WAL durability latency. A read-only Codex diagnostician, given the
     command, traces, history and diff, found no code defect. Why fsync was
     slower in those windows is unproven: device or writeback contention,
     scheduling, or background object writes. The direct encoder is not shown
     to be responsible. Its CPU work runs on the background persistence lane,
     and these native rows carry no Variant, so sampling is inert.
   - **Fix site:** none established. Changing the encoder, dwell or warmup is
     not supported by this evidence. The maintainer accepted the c1 spread as
     existing fsync-bound variance, and steps 3–4 proceeded.
     The `enc_MiB/s` sampler column does not count direct-encode bytes.

3. Re-run baseline A at `765d5e140` with `64b7f8b25` applied, from a clean
   worktree. The existing A records used 30 s dwell and are not like-for-like.
   Use the same settings and host and the parent's sequential sweep commands:

   ```sh
   WYRD_SCRIBE_SHARD_COUNT=8 mise run benchmark:l1:bifrost-writes
   WYRD_SCRIBE_SHARD_COUNT=1 mise run benchmark:l1:bifrost-writes
   ```

   *Evidence:* worktree `../wyrd-baseline-a`, branch `baseline-a-dwell10`,
   commit `85676d9f1`. The `64b7f8b25` cherry-pick conflicted only in the
   TASK-004 document, and the baseline kept its version. The code applied
   cleanly. Both sweeps exited 0, with 12/12 VALID:
   - 8 shards: `20261129t155415635z-85676d9f1`;
   - 1 shard: `20261129t162844933z-85676d9f1`.

4. Run checkpoint 5's full clean writes sweep exactly as TASK-004 checkpoint 5
   and Runners specify, as the last required execution step:

   ```sh
   mise run benchmark:l1:bifrost-writes
   ```

   Record the qualification settings. Every case must be VALID. Do not
   substitute `--allow-dirty`, partial coverage or profiling for this run.

   *Evidence:* the sweep ran on a clean tree at `05e951243` with default
   settings (8 shards, 10 s dwell). It exited 0 with 12/12 VALID. Record
   `20261129t170327902z-05e951243`. The comparison and verdict are recorded
   in TASK-004 checkpoint 5 under “Closeout evidence”: performance stays
   pending.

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

## Follow-up (maintainer-requested, independent of this task's closure)

Profile why write CPU efficiency falls from c1 to c64. The two should
ideally match.

At 1 shard (B, record 20261128t080607029z), CPU µs per row from c1 to c64:

| Case | c1 → c64 | Change |
|---|---|---|
| logs | 17.9 → 25.9 | +45% |
| spans | 19.8 → 24.9 | +26% |
| 1 KiB spans | 35.2 → 52.6 | +50% |
| native | 1.03 → 1.57 | +52% |

For logs, MiB per CPU-second falls from 67.9 to 45.7. Requests are the same
size at c1 and c64: 512 OTLP rows and 16,384 native rows.

Already ruled out:
- group commit;
- retries or errors;
- tracing export;
- late rows;
- heap sampling;
- "c1 never flushes".

Candidates:
1. Concurrency overhead (`execution_lanes.rs:461`, `recorder.rs:175`).
2. More maintenance per row (`claim_merge.rs:230`).
3. Accounting (`capacity.rs:163`).

Settle it on a tree without temporary diagnostic logging with this command:

```sh
mise run benchmark:l1:bifrost-writes -- --cases otlp-logs-c1,otlp-logs-c64 --profile cpu
```

## Exclusions

No change to memtable structure, staged path, publisher, writer properties,
WAL, dwell beyond keeping 10 s, case clock or public settings. No migrations,
new benchmarks or push.
