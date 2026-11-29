---
id: TASK-004
status: proposed
spec: SPEC-bifrost-write-throughput-and-retention
spec_revision: 5
approval: approved
obligations: REQ-014–019, REQ-021–029
dependencies: existing revision-4 pipeline
---

# Shared volume WAL and independent key flushing

## Outcome and approval boundary

A busy tenant/table accumulates and flushes its own data without repeatedly
freezing quiet keys. More shards supply CPU while sharing one volume's group
commit. Target-size keys publish directly; small members pay one sorted-run
cost and share durable publication state through their claim.

This is the one proposed task for the whole redesign. It implements
approved revision 5 under the enacted authority revisions in
architecture/bifrost-design.md and the related operations contracts.
TASK-003 is unchanged and is not reopened or reimplemented.

The finalized source is design/write-path-redesign.md: Proposed implementation
steps 1–5, Hot-key test, Verification, and Settled questions. Delivery stays
shared WAL → key routing → per-key flush → staging. A/B runs occur at the
routing boundary; there is no public routing switch. As design step 1
specifies, the shared-WAL increment includes retirement and
cap-triggered pinning-key flushes through the existing custody path. General
size/dwell/memory independence and removal of whole-shard rotation remain the
third increment. A includes the shared WAL/cap but retains batch routing and
normal shard-wide rotation. The current hot target,
Forge, Oracle live-tail behavior and file_list shape remain unchanged. No
migration, new setting or multiple-volume deployment is proposed.
Conditional hot-key spreading needs the measurement decision before scope grows.

## Existing owners and connected flow

The existing implementation is in crates/vala/vala-bifrost-redux/src/scribe/:
shards.rs owns routing, scheduling, GroupWalState and generation rotation;
wal.rs owns WAL IO; memtable.rs and geometry.rs own mutable data and triggers;
member_stager.rs and hot_stage.rs own staged custody; assembly.rs,
claim_assembly.rs, staging_runtime.rs and persistence.rs own claims,
publication and restart. Keep ScribeAdmission as the resource owner.

Per-shard WAL pipelines cannot share a single sync across shards. Move the
existing writer pipeline to volume ownership rather than adding a second
coordinator. The current cohort-wide rotation forces unrelated keys to stage;
change that owner to independent flush selection. Extend the current stage and
claim owners to footer metadata and per-claim durability instead of layering
another lifecycle beside them. Private layout and test-support seams remain
implementation-owned.

Inputs are authenticated production ingest batches and existing table metadata,
admission and recorded retry/replay identities. Shards submit encoded records
to the shared writer. Durable accepted rows feed the owning memtable; its frozen
keys feed either direct claims or sorted runs. Claim records and runs supply
restart ownership; persistence supplies existing fenced file_list publication
and lineage. Recovery, receipt cleanup and existing query source selection
consume that custody through their current paths. Acknowledgement remains at
WAL sync plus batch fence and visibility, before downstream staging/publication.

Internal tests belong to the existing redux owners and integration target.
Connected caller/restart journeys belong in
crates/wyrd/wyrd-testing/tests/bifrost/scribe/ using the existing server/cluster
fixtures and real repository Postgres. Existing Bifrost Rust, Python,
TypeScript and MCP/HTTP journeys remain the surface regression proof; do not
multiply internal routing tests into every SDK. Benchmark cases and case-record
readings belong to the existing capacity harness in
crates/wyrd/wyrd-testing/src/bin/capacity/ and its benchmark report owners.

## Ordered scenarios and implementation evidence

Each journey has one observed RED before its production changes, then GREEN
for all its cases. Record assertion locations, actual focused commands, RED
failures, GREEN results and limitations in that journey. All three change
existing behavior; none skips RED. Existing safeguards need regression proof,
not manufactured failures. Follow the verification checkpoints below between
increments; journey B remains open across its routing measurement.

### A. Writes from many shards share one durable acknowledgement and survive restart

REQ-014–019, REQ-021–022. A caller uses the SDK to submit concurrent batches
for multiple tenant/table keys to WyrdTestServer on one real WAL volume with
repository Postgres, then reads through the SDK after restart. Start under
existing batch routing. The production coordinator must share one sync across
shards while each ACK completes after its own fence and visibility, independently
of later unrelated IO. Use deterministic boundaries to prove repeated two-slot
reuse and later writes during earlier fencing; retain ordering, conflict,
bounded-ownership and partial-failure regressions without reimplementing them.

Cases cover retirement against the minimum unflushed WAL position, including
accepted ownership not yet in durable replacement custody; exceeding the
rescoped WYRD_MAX_FILE_SIZE_ON_DISK (default 4 × the memtable budget) flushes
only keys pinning the oldest segment. Other keys stay writable. The hot object target stays unchanged.
Restart at custody/retirement boundaries and after lost-response acceptance:
every acknowledged or canonically accepted row is read exactly once, unfenced
attempts stay absent, and recovery-required receipts remain protected. Use the
existing custody path here; general size/dwell/memory independence follows B.

*Maintainer decisions (recorded before production changes).* Each SLICE and
COMMIT record carries its recorded shard ID under a WAL version bump; older
per-shard segments keep replaying from their segment headers (spec.md REQ-023
"maps recorded shard IDs"; the pod-local record layout is implementation-owned).
REQ-014 is followed as written: the volume writer has two group slots and one
group fence at a time, the group holding every shard's waiting work; the A
baseline measures whether that limits throughput.

Tier 1, SDK → WyrdTestServer + repository Postgres → SDK, owned by the Scribe
journey suite. Separate per-shard WALs make shared-sync coverage RED. A focused
owner unit test covers WAL-cap pinning-key selection more cheaply; do not add
per-case tier-2 tests that repeat the journey. Capture baseline A after GREEN,
before changing routing.

*Evidence.* RED observed before production changes:
`shared_wal::multi_shard_writes_share_one_volume_wal_and_survive_restart`
(`crates/wyrd/wyrd-testing/tests/bifrost/scribe/shared_wal.rs:132`) failed with
"every shard must append to the volume's one WAL stream": four directories
`…/shard-00`…`shard-03` (left 4, right 1). Command:
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all -E "test(=shared_wal::multi_shard_writes_share_one_volume_wal_and_survive_restart)"'`.

Shared lane GREEN (commit 01b2d619f): WAL v9 records carry the shard in flags
bits 16..24, every shard appends to lane `shard-00`, and replay keys
accumulators by recorded shard. Same command passes (3.0 s);
`mise run test:bifrost:journey:scribe` 54/54;
`mise run test:bifrost:integration:redux` 1112/1112; Scribe lib with Postgres
(`… cargo nextest run -p vala-bifrost-redux --lib -E "test(/scribe::/)" --run-ignored=all`)
473/473. Owner tests: `wal::tests::a_shared_segment_waits_for_every_appending_shard`
(a shared segment is deleted only after every appending shard retires it) and
`wal::tests::records_carry_their_shard_and_v8_segments_replay_under_their_header`.
Deleted `a_shard_retires_while_another_shard_holds_its_retirement_locks`: it
pinned per-shard directory independence, which REQ-021 removes. Fixed
`manifest::advance`, which silently skipped a watermark when the shard's
directory was absent (now creates it).

Volume pipeline GREEN (REQ-014/021): `scribe/shards/volume.rs::VolumeWriter`
owns the volume's two slots; it merges every shard group waiting when its
producer is free, writes each part's SLICE/COMMIT records, issues one sync,
then one fence per tenant across parts (`fence_group` now takes parts). The
next volume group fences only after every part of the older one settled, so
post-fence insertion failure still stops later fencing. Shards keep their
admission-side slot bookkeeping (identity exclusion, layout pins, publish/ACK
order) and dispatch their younger group once the older is durable; write,
sync and fence execution moved to the volume owner. Each volume part is one
shard group (≤ 64 requests); a volume group holds at most one part per shard.
Owner test `shards::tests::pg_tests::one_sync_and_fence_cover_every_shard_waiting_for_the_volume_writer`
(shards.rs, assertions on sync count and fence `xmin`): two shards waiting
behind a held sync are covered by exactly one sync and one tenant transaction;
mutation (one part per volume group) fails it with 3 syncs vs 2. Diagnosis:
`group_commit_crash_between_sync_and_fence_restores_nothing` failed
("a group's fences commit atomically") because dropping the owner no longer
cancels a fence running in the writer task; independent diagnostician
confirmed; production aborts the writer with the shard tasks, so the test now
aborts the owner's writer task as part of its crash. Results: Scribe lib with
Postgres 474/474; `mise run test:bifrost:integration:redux` 1114/1114;
`mise run test:bifrost:journey:scribe` 54/54; clippy clean. TDD: VIOLATED for
this scenario — production code preceded its owner test.

WAL cap RED (before production behavior; the only prior change is the
`ScribeGeometry::with_wal_retained_bytes` field and builder the case needs
to compile): `shared_wal::the_wal_cap_flushes_only_keys_pinning_the_oldest_segment`
(`shared_wal.rs:325`) failed with "the cap must flush the key pinning the
oldest segment; the WAL holds 27318042 bytes against a 4194304-byte cap".
Two shards, 1 MiB segments, a four-segment cap; batch ids are steered with
the public `routing::shard_for` so one quiet key pins segment 0 on shard 1
while a busy key writes about three caps on shard 0. Diagnosis of an earlier
draft with 64 KiB segments, which passed once without a cap: shard 1 rotated
on `wal_encoded` (`bifrost_scribe_flush_total{trigger="wal_encoded"}`, trace
"rotation settled shard_id=1") because its share of `bifrost.system.audit_log`
rows exceeded the segment, so rotation, not a cap, flushed the quiet key; the
1 MiB segment keeps shard 1 below its own rotation (0 shard-1 rotations in the
RED trace). Same command form as the shared-lane RED.

WAL cap GREEN: the same command passes (about 6 s, 4 runs). Assertions:
`shared_wal.rs:332` (the pinning key leaves the memtable), `:341` and `:355`
(the later quiet key stays writable before and after the WAL shrinks), `:347`
(the WAL drops under the cap), then exact SDK read-back of all three tables.
`wal::SegmentOwners` tracks the live bytes per segment (removed on deletion)
and reports the oldest segment still referenced or appended. On the existing
1 s `FlushExpired` tick, `ShardOwner::wal_cap_keys` (shards.rs:2343) selects
only keys whose `wal_segments` hold that segment once the live bytes exceed
the cap, and flushes them through `flush_keys` under the new `wal_cap` trigger.
That reuses the existing custody and retirement path; no new task, wait or
setting. Owner test `shards::tests::the_wal_cap_selects_only_keys_pinning_the_oldest_segment`
(shards.rs:12431) was written after the code, so it has no RED of its own.
Mutation (select every writable key): the journey fails at `:355` and the owner
test fails at `:12431`; both restored. The hot object target is unchanged: it
stays `min(512 MiB, Forge target)` (`config.rs` test
`scribe_geometry_is_derived_from_independent_configured_fields`).
Reversible decisions:
- Until B redefines `WYRD_MAX_FILE_SIZE_IN_MEMORY` as the pod budget, the
  default cap is 4 × the total memtable capacity (shards × per-shard limit),
  which becomes 4 × the budget as written once B lands.
- A WAL segment is a quarter of the cap (512 MiB at defaults, unchanged).
- The capacity harness's `HOT_ENV` drops `WYRD_MAX_FILE_SIZE_ON_DISK`. Its
  16,384 MB memtable limit derives a cap and segment that never flush or
  rotate, and its hot target moves from 1 GiB to 512 MiB under the authority
  rule.
Results:
- `mise run test:bifrost:journey:scribe` 55/55.
- `mise run test:bifrost:integration:redux` 1115/1115.
- `wyrd-server` config tests 39/39 and `scribe::geometry` tests 2/2.
- `cargo nextest run -p wyrd-testing --bin capacity` 116/116.
- clippy (`-D warnings`) and fmt clean; `git diff --check` clean.
TDD: PASS for this scenario; the journey RED came before production code.

Retirement, restart and lost-response proof (existing behavior; regression
journey, no RED expected):
`shared_wal::retirement_waits_for_the_oldest_unflushed_key_across_an_abrupt_restart`.
- Setup: two shards and 1 MiB segments. A quiet key on shard 1 writes the
  first segment. A busy key on shard 0 writes 24 requests, so its
  generations reach durable staging while its newest generation and the
  quiet key stay accepted but outside custody.
- Retention: an awaited retirement pass (new test-support seam
  `ScribeImpl::retire_committed_for_test`, the age tick's pass awaited) keeps
  every segment from the quiet key's position onward (`shared_wal.rs:458`).
- Restart: the pod is terminated without a drain. The replacement reads both
  tables exactly once.
- Lost responses: resending the replayed quiet request and a staged busy
  request under their original batch ids, from the same credential, is
  acknowledged and adds no row.
- Positive control: once the quiet key is flushed, the same pass deletes the
  segment it pinned.
- Mutation: with segment ownership ignored and the frontier prefix skipped in
  `delete_closed_segments_in`, the journey fails at `:458`. Either guard alone
  survives because the other one still holds; restored.
- Diagnosis (test defect): the first retry returned `BatchConflict`.
  Symptom: `shared_wal.rs`, the retry after the restart. Evidence: the trace
  shows `sub_principal_id` and `act_principal_id` digests differing
  (`3339e124…` → `a19726b0…`) and the fence comparison logging
  `divergent=["slice_set_digest", …]`. Cause: `tenant_client` creates a new
  service principal per call, and the batch identity includes the writer.
  Fix site: the test now creates one key (`tenant_key` + `endpoint_client`).
  An independent diagnostician confirmed that production is correct and no
  other caller is affected.
- Recovery-required receipts: covered by existing proof, now running on the
  shared WAL lane: `lifecycle::restart_restores_accepted_rows_after_handed_off_receipts_are_deleted`,
  `lifecycle::staged_rows_restore_and_retire_once_after_their_receipt_is_deleted`
  and `lifecycle::a_restart_serves_reads_while_its_first_receipt_sweep_is_blocked`
  (within `mise run test:bifrost:journey:scribe` 55/55). Limitation: these run
  on one shard; receipt handoff is per batch and does not depend on the shard
  count.
- Results: the `shared_wal::` journeys pass 3/3 on each of two consecutive
  runs; clippy is clean.
- TDD: NOT_APPLICABLE (existing behavior, regression proof).

Journey A: GREEN. Next is baseline A.

### B. A busy table does not force quiet tables to stage

REQ-023–024. A caller submits SDK batches with distinct batch IDs for busy
and quiet tenant/table keys to WyrdTestServer + repository Postgres, then reads
the accepted rows through the SDK, including after restart with a changed
shard count. In the routing half, one tenant/table reaches one shard, retries
keep their recorded shard, and replay maps recorded shards onto the running
count. Preserve tenant isolation and negative retry coverage. Measure B at
this boundary before implementing independent flush triggers.

In the flush half, production ingest makes the busy key reach its own target
while a quiet key on the same shard stays writable and unstaged. Exercise the
quiet key's own dwell (default 600 seconds) and Scribe-owned memory pressure
with differently sized keys: only eligible keys freeze, largest first above
7/8 of the pod-wide WYRD_MAX_FILE_SIZE_IN_MEMORY budget (2 GiB default), with
retryable pressure at the full budget and startup refusal below 4 × the hot
object target. Preserve exact tenant/table/version/physical-partition
boundaries, admission, accounting transfer, barriers and shutdown/drain
semantics; do not flush to relieve memory Scribe does not own.

Tier 1, SDK → WyrdTestServer + repository Postgres → SDK, owned by the Scribe
journey suite. One journey RED exposes batch-inclusive routing and whole-shard
rotation; complete GREEN after both halves. Focused owner unit tests cover
routing (including recorded retry/replay destinations) and trigger selection
(including largest-first) where cheaper than the journey. No duplicate
per-case tier-2 proof is required.

*Evidence.* RED, observed before any production change:
`key_flush::a_busy_table_flushes_alone_on_its_own_shard_across_a_shard_count_change`
(`crates/wyrd/wyrd-testing/tests/bifrost/scribe/key_flush.rs:138`) failed with
"one shard must hold each key of key_busy_…, not one bucket per batch-id
lane" (left 4, right 1): on four shards, 16 fresh batch ids of one table
left one `SealKey` in four shard buckets. After the restart, the same case
checks the flush half on one shard with a 1 MiB hot target: the busy key
flushes on its own target, and the quiet key stays writable with nothing
frozen. Command:
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all -E "test(=key_flush::a_busy_table_flushes_alone_on_its_own_shard_across_a_shard_count_change)"'`.

Routing half GREEN. `routing::shard_for(tenant, table, shard_count)` hashes
only the tenant and canonical table FQN. `ScribeShardSet::lane_for` and
`shard_for`, and the ingress caller, route by key. Replay still dispatches by
recorded shard modulo the running count (`execution_lanes.rs`), unchanged.
The same journey now passes `key_flush.rs:138` (one bucket per key on four
shards). After the restart to one shard, the retry of a pre-restart batch
under its original id is acknowledged (`:153`). The journey then fails at
`:179`, "the busy key must flush on its own hot target" (writable 60,933,168
bytes, immutable 0). That is the flush half's expected RED, before any flush
change. The owner test
`routing::tests::scribe_routing_is_a_key_function_that_reaches_every_lane`
covers lane range, key equality, the tenant and namespace inputs, and that
128 tables reach all 16 lanes. It was written with the routing change, so it
has no RED of its own; the journey RED came first.

Tests that steered keys onto lanes by batch id were re-expressed, not
weakened:
- Replay and owner tests that need one key on two lanes, as after a
  shard-count change, now record explicit shard ids through
  `WalWriter::append_and_commit_on_shard_for_replay_test`. These are
  `replay_watermark_covers_only_its_own_shard`,
  `replay_restores_multi_shard_seal_key_to_recorded_lanes` (which now asserts
  that the replayed lane set equals the written one), and the shard-0 owner
  tests.
- `a_shared_segment_waits_for_every_appending_shard` uses two tables on
  different shards.
- The journeys choose table names per shard (`shared_wal.rs::name_on`).
- `routing_reaches_every_lane_and_multi_key_owner` was deleted. It duplicated
  the routing owner test, and two keys sharing a lane is pigeonhole.
- REQ-023 forbids one table's memtable spreading across shards. So
  `cross_shard.rs`, renamed to
  `scribe_multi_shard_generations_publish_packed_objects_once`, dropped its
  spread and cross-shard-member assertions. It keeps exact-once, fewest-row-group
  packing for every object, and the idempotent second pass on four shards.
  Its only caller of `published_scribe_claims_for_test` went with it.

Diagnosis, WAL cap journey (`shared_wal.rs:242`, `NotFound` on 1 of 2 traced
runs, `WYRD_LOG=info,vala_bifrost_redux::scribe=debug`):
- **Symptom:** `wal_bytes` panicked "a WAL segment is readable: NotFound" in
  the shrink loop (`:345`).
- **Evidence:** the trace shows 36 retirements during polling. `wal_bytes`
  lists segments with `read_dir`, then calls `metadata` on each.
- **Cause:** a segment is retired between the listing and the `metadata`
  call.
- **Fix site:** `wal_bytes`, which serves all of its callers (`:335`, `:345`,
  `:349`). A segment that has disappeared counts as 0 bytes; any other error
  still panics.
- **Diagnostician:** agreed on the cause and fix site, and found no Scribe
  defect. It noted the same list-then-read pattern in `write_read.rs:1268`
  and `server/owner_inspection.rs:260`, where it is not reached while
  segments retire.

Results:
- `test:bifrost:integration:redux`: 1114/1114.
- Scribe journey binary: 56/58. The 2 failures were key_flush `:179`
  (expected) and the WAL-cap race, since fixed.
- `shared_wal::*` plus `cross_shard::*`: 4/4 on each of 3 runs.
- clippy (`-p vala-bifrost-redux -p wyrd-testing --all-targets`), fmt and
  `git diff --check`: clean.

Flush half, size target and removal of whole-shard rotation: GREEN.
- A key's own target is the hot object target
  (`geometry.staging_target_file_size_bytes()`, in memtable bytes).
  `ShardOwner::flush_keys_at_target` freezes each touched key that reached it,
  alone, after its group's acknowledgement. A failure stays in `seal_retry`.
  The journey now passes `key_flush.rs:179`: the busy key flushes, and the
  quiet key on the same shard stays writable with nothing frozen.
- Whole-shard rotation is deleted, along with everything that existed only to
  support it:
  - `ShardRotationProjection`, the rotate/close paths, the owner's generation
    clock and byte fields, and `GroupPipeline::rotating`.
  - `ScribeWalIoOp::CloseActiveGeneration`, `WalHandle::close_active_generation`
    and the WAL's per-shard activity counters. A test-only
    `close_segment_for_test` takes the place of the close.
  - `Memtable::freeze_all_nonempty`.
- Group dispatch is now synchronous; it no longer awaits anything.
- Ten tests that asserted whole-shard rotation were deleted. Their subject no
  longer exists, and per-key size, age and pressure are covered by the
  journey and the existing memtable and owner tests:
  - In `shards.rs`: `automatic_rotation_ors_all_projected_writer_thresholds`,
    `distinct_wal_and_memtable_thresholds_drive_owner_rotation`,
    `root_admission_is_distinct_from_shard_rotation`,
    `shard_owner_rotation_swaps_complete_generation_before_fresh_append`,
    `automatic_age_rotation_is_whole_shard_below_high_water`,
    `shard_owner_owns_one_wal_memtable_age_and_mailbox` and
    `a_group_needing_rotation_waits_for_the_dispatched_group`.
  - In `memtable.rs`: `automatic_rotation_swaps_all_keys_before_incoming_unit`,
    `cohort_snapshot_contains_every_nonempty_seal_key` and
    `expired_bucket_discovery_feeds_complete_nonempty_freeze`.
- Two tests kept their key-level assertions and dropped the whole-shard ones:
  - `selective_pressure_freezes_only_its_chosen_key`, which no longer checks
    the generation clock or the WAL.
  - `nonzero_shard_survives_size_age_and_pressure`, which drops the
    full-rotation tail.

Diagnosis: two journeys failed after rotation was removed (traces with
`WYRD_LOG=info,vala_bifrost_redux::scribe=debug`). A read-only diagnostician
received only the commands, the traces and the diff, and agreed on both
causes.

1. `shared_wal::the_wal_cap_flushes_only_keys_pinning_the_oldest_segment`
   - **Symptom:** the test failed at `:356`, "shrinking the WAL must not
     flush a key that pins no old segment".
   - **Evidence:** all 5 flushes are `trigger="wal_cap"`. The busy key's
     generation covering `47.wal` commits. 37 ms later the cap flushes the
     later quiet key, which is the only record in `48.wal`.
   - **Cause:** `SegmentOwners::retained` counts released but undeleted
     segments in `bytes`, yet leaves them out of `oldest_owned`. The cap
     therefore names the next segment's keys, and flushing them frees
     nothing. Whole-shard rotation used to retire the busy shard's segments
     about every 1 MiB, which hid this.
   - **Fix site:** `SegmentOwners::retained`, the only source behind
     `WalHandle::retained` / `WalWriter::retained` and the only production
     consumer, `wal_cap_keys`. It now names the oldest segment on disk only
     while a shard still needs it.
   - **Proof:** RED, then GREEN, owner test
     `scribe::wal::tests::a_released_segment_awaiting_deletion_names_no_segment_to_flush`.
     RED was "left: oldest_owned: Some(\"1/00/1.wal\"), right: None".
     `shared_wal::*` plus `key_flush::*`: 4/4 on each of 3 runs.
2. `qualification::scribe_512_mib_physical_object_qualifies`
   - **Symptom:** the test failed at `:102`, "no published object reached
     the production 536870912-byte staging target; sizes were [457240900,
     185392835]".
   - **Evidence:** a single `trigger="size"` freeze forms its own claim.
   - **Cause:** the key now freezes at 512 MiB of raw Arrow, which encodes to
     457 MB. The test's expectation of an object of at least 512 MiB
     *encoded* conflicts with the authority. `bifrost-design.md` says "a
     target-size frozen key uploads directly; smaller ready members drain
     once their summed raw (uncompressed Arrow) bytes reach it", and REQ-024
     says "its own bytes reaching the hot object target".
   - **Fix site:** the test.
   - **Re-expression:** before the explicit flush, the key must already have
     frozen at the production target (writable bytes below the target). The
     largest object holds more rows than every residue. The footer,
     promotion-record, checksum, exactly-once and resource assertions are
     unchanged.

TDD: the size-target journey RED (`:179`) preceded the change. The WAL-cap
owner test RED preceded its fix.

Results:
- Scribe journey binary: 58/58.
- `test:bifrost:integration:redux`: 1105/1105. That is 1114 − 10 deleted + 1
  added.
- clippy, fmt and `git diff --check`: clean.

Pod memtable budget and startup refusal: GREEN.
- `WYRD_MAX_FILE_SIZE_IN_MEMORY` is now the pod-wide budget, default 2048 MB
  (`DEFAULT_MEMTABLE_BUDGET_BYTES` = 2 GiB). `ScribeGeometry::check_derived`
  refuses a budget below `MEMTABLE_BUDGET_HOT_TARGETS` (4) × the hot target as
  `Incoherent { field: "memtable_budget_bytes" }`, overflow included (checked
  multiplication). The derived WAL cap is 4 × the budget (8 GiB), whatever the
  shard count; this closes the A reversible decision above. A per-key early
  seal is validated against the hot target, not a per-shard limit.
- RED, before the geometry change:
  `scribe::geometry::tests::the_pod_memtable_budget_holds_four_hot_targets_and_sizes_the_wal_cap`
  failed with "left: 536870912, right: 2147483648". GREEN after it, together
  with the existing geometry tests (3/3).
- Startup refusal is proven at the owner tier, as a mechanical deviation from
  a journey case: `WyrdTestServer` takes an already-validated geometry, so it
  cannot boot an invalid one. `config::tests::scribe_geometry_is_derived_from_independent_configured_fields`
  checks a 2047 MB budget is refused against a 512 MiB target, and that 1024 MB
  is accepted against a 256 MiB Forge target. The geometry check moved out of
  `ScribeRuntimeConfig::validate` into `Config::validate`, which knows the
  resolved Forge target. Before, it validated against Forge's default, which
  would refuse a valid budget under a smaller Forge target. Boot already
  refuses through `scribe_geometry` with the resolved target.
- `ScribeGeometry::for_uniform_shard_rotation` became `for_memtable_budget`,
  which takes the hot target too, because a budget is only valid against its
  target. `shard_generation_rotation_usize` is deleted. The boot
  `immutable_limit_bytes` now holds two hot targets per staging worker
  instead of two per-shard rotation limits.
- Maintainer decision after review: a WAL segment is a sixteenth of the cap
  (`WAL_RETAINED_SEGMENTS` = 16), 512 MiB at the default 8 GiB, so each
  retirement or cap flush moves a sixteenth of the cap rather than a quarter.
  `config::tests::scribe_geometry_is_derived_from_independent_configured_fields`
  asserts 512 MiB at the defaults, 4 MiB under a 64 MiB cap and 1 GiB under a
  16 GiB cap (`wyrd-server` config tests 86/86).
- Results: Scribe journeys 58/58, `test:bifrost:integration:redux`
  1106/1106, `wyrd-server` config tests green. clippy and fmt are clean.

Memory pressure RED, before any pressure change:
`key_flush::memory_pressure_freezes_the_largest_keys_first` (`key_flush.rs`)
uses one shard, a 1 MiB target and a 4 MiB budget. Four tables write 12, 14,
11 and 13 sixteenths of the target, with the largest second. They hold 50/64
of the budget and nothing freezes. A fifth table writes 9 sixteenths, which
makes 59/64. The case sizes the keys from a 1,000-row probe of measured
memtable bytes per row. The first run used a 16 bytes/row constant. Every key
then froze on its own target, which is a fixture calibration failure, not RED.
The RED was "the largest key must freeze past 7/8 of the budget". The key
`pressure_1` held `writable_bytes: 943516, immutable_bytes: 0` after 30 s.
The command is the journey command with
`-E "test(=key_flush::memory_pressure_freezes_the_largest_keys_first)"`.

Memory pressure, first attempt: unexpected failure.
- **Symptom:** after `ScribeGeometry::memtable_pressure_release_bytes` and
  `ScribeImpl::refuse_at_memtable_budget` landed, the journey still failed
  the same way. `pressure_1` held `writable_bytes: 943516` after 30 s.
- **Evidence:** in the trace (`WYRD_LOG=info,vala_bifrost_redux::scribe=debug`),
  every "governor tick snapshot" line after the writes reads
  `active=3342114 … metadata=188343`. That is below 7/8 of 4 MiB
  (3,670,016), so no "requesting coordinated" seal is logged.
- **Cause (read-only diagnostician):** test sizing. The case sized keys by
  extrapolating a 1,000-row probe, but `retained_arrow_bytes` charges whole
  buffer allocations, so bytes per row vary with batch size (about 250 for
  `pressure_1`, about 197 for the rest). The pod reached only 79.7% of the
  budget, and nothing asserted that the last write crossed 7/8. The pressure
  code correctly did nothing.
- **Consequence for the RED above:** it never reached the threshold either,
  so it is not a valid RED. It is superseded by the valid RED below.
- **Fix site:** the test. Each key fills by measured writable bytes, and the
  case asserts that the last key takes the pod past 7/8.

Memory pressure, second attempt: unexpected failure, 3/3 runs.
- **Symptom:** `key_flush.rs:323`, "below 7/8 of the budget nothing freezes".
  `pressure_1` was frozen (`immutable_bytes: 931392`) while the four test
  buckets summed to 3,318,084 bytes, under the 3,670,016 mark.
- **Evidence:** one "requesting coordinated … seal trigger=\"pressure\"
  to_release=3598 victims=1", so Active read about 3,673,614 bytes.
- **Cause (second read-only diagnostician):** the budget counts every
  writable key on the pod, including `bifrost.system.audit_log`. Each
  permission-checked append adds an audit row, and the case's 64-row requests
  produced 455 audit batches against 171 of its own. The audit key held the
  remaining ~355 KB. Ledger and buckets agree. The seal fired correctly.
- **Fix site:** the test, again. `pod_writable_bytes` sums every bucket of
  the inspection snapshot, audit included, for the before-trigger check and the
  trigger goal. `fill_to` sizes each request at half the remaining gap from
  the bytes per row measured so far, so a key reaches its share in a few
  requests and audit growth stays small. No production change was needed for
  either failure.

Largest-first above 7/8 and retryable pressure at the full budget: GREEN.
- `ScribeGeometry::memtable_pressure_release_bytes(writable)` returns the
  excess over 7/8 of the budget. `ScribeGeometry::memtable_budget_full`
  reports the full budget. `ScribeImpl::request_pressure_seal` (renamed from
  `request_pressure_seal_toward_low_water`) takes the larger of the ingress
  release and the budget release over the pod's Active bytes. It reuses
  `select_pressure_victims` (largest first) and `request_pressure_flush`, from
  both admission and `check_age`. `refuse_at_memtable_budget` runs before
  `AdmissionController::try_reserve`. Past 7/8 it requests the seal; at the
  full budget it returns `IngestBusy` and records
  `bifrost_scribe_rejections_total{reason="memtable_budget"}`, a new label
  value beside `unstaged`, `cleanup` and `in_flight`. The geometry field on
  `ScribeImpl` is no longer test-only.
- Only Scribe-owned writable bytes (`MemoryCategory::Active`) drive the
  budget. The existing `process_memory` refusal still covers memory Scribe
  does not hold, so nothing flushes for it.
- Valid RED (pressure files stashed, current test): "the largest key must
  freeze past 7/8 of the budget", with `pressure_1` at
  `writable_bytes: 920380, immutable_bytes: 0`. GREEN with them restored:
  `key_flush::*` 2/2 on each of 3 runs.
- Owner tests, written with the code, so no RED of their own:
  `scribe::geometry::tests::memtable_pressure_starts_past_seven_eighths_and_refusal_at_the_full_budget`
  and
  `scribe::ingress::tests::the_full_memtable_budget_refuses_writes_as_retryable_pressure`.
- Full-budget refusal journey case, required by maintainer review:
  `key_flush::the_full_memtable_budget_refuses_writes_until_pressure_frees_memory`.
  On a 4 MiB budget, four tables at 12/16 of the 1 MiB target and one
  5,000-row request below its own target take the pod to the full budget; the
  next SDK request gets `WYRD_VALA_429_INGEST_BUSY`; the same request's retry
  is admitted once seals run, and every row reads back once. The case holds
  pressure seals while it fills through the test-support
  `ScribeImpl::pause_pressure_seals_for_test` / `resume_pressure_seals_for_test`
  gate in `request_pressure_seal`, which covers both admission call sites and
  the lifecycle tick. Production refusal already existed, so this case has no
  RED of its own. Results: `key_flush::*` 4/4 on each of 3 runs.
  - Diagnosis of the case's first three runs (all test sizing):
    - **Symptom:** the fill froze `full_0` (13/16 prefill), then the trigger
      fell short of the budget (530 KB against about 900 KB intended), then
      the calibration requests crossed 7/8.
    - **Evidence:** one `to_release=400` seal; the trigger key read
      530,452–538,008 bytes; a `to_release=24276` seal on an audit admission.
    - **Cause (read-only diagnostician):** a request is charged in steps.
      Three stamped UUID-string columns grow buffers by doubling, and three
      null columns carry a fixed 1,024-byte buffer each. Audit writes add
      6–13 KB per request through the same admission. The trigger's own audit
      write could also request the 7/8 seal before the probe arrived.
      Production accounting, the 7/8 seal and the refusal are all correct.
    - **Fix site:** the test, plus the test-support seal gate. A first gate on
      the lifecycle tick alone was replaced by the gate in
      `request_pressure_seal`.
- Hot-path waits: admission adds one in-process governor lock read
  (`category_bytes`) per request, and a fire-and-forget seal request past 7/8.
  It adds no PostgreSQL, object-storage or Vault wait.
- Results: Scribe journeys 59/59, `test:bifrost:integration:redux`
  1108/1108, clippy (test-support and default) clean, fmt and
  `git diff --check` clean.
- TDD: the journey's first two REDs were invalid fixture failures, recorded
  above. The production pressure code was written before a valid RED existed.
  The valid RED was then observed by stashing it. This is a TDD process
  violation for this scenario.

Dwell: GREEN on existing behavior, so there is no RED.
`key_flush::a_quiet_key_flushes_on_its_own_dwell` (`key_flush.rs`) runs one
shard with a 4 s dwell, all size limits out of reach. An old table writes, and
a young table writes 2 s later. The old key freezes once its own dwell passes,
while the young key stays writable with nothing frozen. Both tables read back
exactly their rows. The case passed on its first run: `Memtable::expired_seal_keys_for_shard`
already filters per bucket by `is_age_expired`, so no production change was
needed. Results: `key_flush::*` 3/3 on each of 3 runs, clippy clean.

The flush half is complete.

`bifrost_scribe_rejections_total{reason="memtable_budget"}` is kept as REQ-024's
retryable pressure and is now zero-initialized with the other boot reasons
(`ScribeImpl::install_boot_metrics`). The operations runbooks hold no list of
Scribe rejection reasons to extend (`architecture/operations/runbooks.md`,
`reliability-and-recovery.md`); adding one is an `architecture/` edit left to the
maintainer.

### C. Accepted rows publish with fewer durable steps and recover after a crash

REQ-025–027. A caller writes target-size and below-target batches through the
SDK to WyrdTestServer + repository Postgres, exercises production flush and
publication, then reads through the SDK before and after restart. Target-size
keys encode and upload directly as claims without a local run or merge;
a direct claim publishes exactly one object.
Smaller members form sorted Parquet runs with footer facts and no record file;
compatible runs of one key merge, with one durable claim record written at
formation and commit. Hold publication
to show ACK independence and retained custody; add no caller wait or publication
identity.

Restart cases cover an unclaimed run becoming Ready, a claim without commit
resuming its original identity, uncertain publication reconciled against
file_list under the claim-derived publication_operation_id, and a crash midway
through the staging fsync batch recovered from retained WAL. Each returns all
accepted rows exactly once without premature retirement. Retain the existing
stranded-claim regression through its focused command below.

Tier 1, SDK → WyrdTestServer + repository Postgres → SDK, owned by the Scribe
journey suite using real local custody and the existing storage fixture.
Per-member record files make this journey RED. Reuse the connected journey's
observations rather than adding tier-2 tests that re-prove its cases. The
journey cannot observe fsync ordering, so one focused owner test in the staging
owner (member_stager.rs / hot_stage.rs), using deterministic IO boundaries
rather than timing, proves that staged-run and directory fsyncs issue together
before their WAL segment retires and that the claim record syncs only at
formation and commit.

*Evidence.* RED, observed before any production change:
`staging::small_members_stage_as_footer_runs_and_publish_once_after_restart`
(`crates/wyrd/wyrd-testing/tests/bifrost/scribe/staging.rs:96`) failed with
"before any claim forms, every staged file is a Parquet run". The staging tree
held `<key>/<shard>-<generation>/member.staged.json` records: two for the
case's members, one for the audit-log key. A staged file counts as a run when
it starts and ends with the Parquet magic `PAR1`, which is the authority's "no
separate per-member record file", not a naming rule. Before that assertion, both
below-target requests were acknowledged and staged while dwell held publication
(`:79`). The case then restarts on the retained root, publishes the unclaimed
runs as one object and reads back all 100 rows once. Command:
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all -E "test(=staging::small_members_stage_as_footer_runs_and_publish_once_after_restart)"'`.

Footer runs and claim records (steps 1–3), GREEN:
- Same command: the journey passes. `key_flush::*` stays 4/4 in the same
  run (`-E "test(/staging::|key_flush::/)"`, 5/5).
- Owner tests in `hot_stage.rs`, written with the new design, so no RED of
  their own:
  - `a_torn_member_is_discarded_with_every_later_generation_of_its_shard`
    (a torn N‑1 discards a complete N on its shard, because the watermark fold
    would otherwise make replay skip N‑1's rows);
  - `a_claim_without_a_commit_recovers_as_itself`;
  - `recovery_fails_closed_on_a_torn_claim_member_or_an_unreadable_claim`;
  - `a_claim_syncs_its_record_only_at_formation_and_commit` (claim record
    syncs at formation and commit only; retirement adds one key-directory
    sync).
- Recovery tests re-expressed against claim records in `staging_runtime.rs`:
  the three `a_claim_crashed_*` partial-removal cases, live-claim resume, the
  committed-removal interruption, stranded publishing (pg) and leftovers (pg).
  The record-state mixed-member test was deleted; partial removal covers it.
- Scribe lib lane with Postgres: 459/459.
  `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cargo nextest run --locked -p vala-bifrost-redux --lib --features test-support --no-fail-fast -E "test(/^scribe::/)"'`.
- Single ready instant: the footer facts and the live registration now take
  `ready_at` from `StageMemberRequest`, so a restored member keeps its live
  age (`restored_stage_republishes_backlog` failed on the encode-time stamp
  before this).
- Diagnosis, `wal_closeout::*_rejection_emits_exact_owner_reason` (4 tests):
  - **Symptom:** `tests/wal_closeout.rs:275` failed in all four.
  - **Evidence:** a trace run shows only the identity-label assertion failing.
    `install_boot_metrics` (ddbb70627) registers
    `bifrost_scribe_rejections_total{reason="memtable_budget"}` at zero.
  - **Cause:** the assertion rejects any rejection key containing `table`, a
    substring of `memtable`. The label is a bounded reason, not identity.
  - **Fix site:** `assert_rejection` only. The emitter
    (`ingress.rs:1059`) and the other substring checks (`mod.rs`,
    `execution_lanes.rs`, `shards.rs`) build no Scribe and were checked.
  - **Diagnostician** (fresh, read-only; given command, trace and diff): same
    cause and fix site. It proposed requiring each rejection key to carry
    exactly one `reason` label. That is applied and is stricter than before.
- `mise run lints` flagged `encode_batch` at 8 arguments; it now takes the
  existing `ArtifactPlan`. It also flagged `clippy::large_futures` at the four
  `Desk::start_with` sites in `sdks/wyrd-sdk-rust/tests/integration/verifier_orchestration.rs`.
  Following 199f0a1c5, `start_with` boxes its deployment start. No assertion
  changed.
- Restart cases, GREEN (written after the production change; the
  journey's RED above came first):
  - `staging::a_claim_interrupted_before_its_commit_publishes_once_after_restart`
    (Unclaimed runs becoming Ready is covered by the first case.)
  - `staging::an_uncertain_publication_is_reconciled_once_after_restart`
    (`staging.rs`, `interrupted_publication_resumes_once_after_restart`)
  - Mechanism: the lifecycle tick claims two dwelled members and pauses at
    the existing `PublicationFenceBarrier`, before or after the fenced
    commit, and the pod restarts on its retained root. Both cases publish
    100 rows once as one object. After the commit, the published identities
    (id, object key, checksum) equal the ones committed before the restart.
  - The trace (`WYRD_LOG=info,vala_bifrost_redux::scribe=debug`,
    `--no-capture`) shows each case's claim id at `assemble_claim` before
    the restart and again after it, so the claim resumed as itself.
  - Command: `... -P journey --run-ignored=all -E "test(/staging::/)"`, 3/3.
- Direct upload (step 4) RED, observed before any production change:
  - `staging::a_target_size_key_publishes_without_a_local_run` failed at
    `staging.rs:384` with "a target-size key publishes without a local run",
    naming `scribe-stage/<key>/0-1/artifact-00000.parquet`.
  - Setup: two requests of 65,536 incompressible `i64` values fill one key to
    its 1 MiB target (`ScribeGeometry::for_memtable_budget`, 256 MiB WAL
    segment and budget). At the paused fenced commit
    (`PublicationFenceBarrier`), a staged run whose footer facts name the
    table still exists.
  - Command: `... -P journey --run-ignored=all -E "test(=staging::a_target_size_key_publishes_without_a_local_run)"`.
- Direct upload (step 4), GREEN:
  - The same command passes. A frozen key at or above the target
    (`StagingRuntime::publishes_directly`) forms its durable claim record
    first (`hot_stage.rs::form_claim` with a `DirectMember`). It then encodes
    into claim scratch on the persistence CPU lane and awaits its predecessor.
    Publication goes through the shared `ClaimPublisher::publish`, with no
    local run and no merge. WAL custody and the immutable rows stay held until
    `commit_retirement` releases the `Published` evidence.
  - One object per direct claim (FIND-TASK-004-M1): at first this encoder
    sealed one object per 102,400-row candidate, sorted each candidate only
    within itself and wrote no final Variant layout. TASK-004-R1 corrected
    this. Its Part 1 holds the RED/GREEN evidence: two owner tests and this
    journey, raised to 131,072 rows, asserting exactly one published object.
  - Diagnosis, `IngestBusy` (`reason="unstaged"`) on the case's second request:
    - **Symptom:** the second `append_values` was refused while the first
      request's direct claim was paused at the barrier.
    - **Evidence:** the trace shows the first request (~6.6 MB raw with
      attribution columns) freezing alone. Its direct claim holds ~15 MB
      Immutable against the unstaged-admission limit
      (`target × 2 × persistence threads`, `boot/mod.rs:698`, ≤ 8 MiB here).
    - **Cause:** backpressure as specified. Direct rows held to the commit
      count against unstaged admission.
    - **Fix site:** the test, which now sends one target-size request.
    - **Diagnostician** (fresh, read-only; given command, trace and diff):
      same cause and fix site. It advised against raising the admission limit.
      It noted that other tiny-target cases could hit the same limit if they
      hold a direct claim. The Scribe journey binary shows none do (65/65 below).
  - Owner test `hot_stage.rs::a_direct_claim_recovers_as_a_floor_until_its_publication_reconciles`.
    It was written after the production code, so it has no RED. An
    unreconciled direct record is a floor at its (shard, generation): a later
    complete member on the shard is discarded and replay restores the rows.
    Once its publication identity is reconciled, its facts fold into the
    watermark and the record is removed. A re-formation that differs only in
    its ready instant is accepted; one naming another WAL range is refused
    (`DirectMember::is_retry_of`).
  - Startup order: `recover_staged_publications` now runs before
    `restore_staging` (`mod.rs`). The reconciled publication identities let
    staging recovery tell a published direct claim from a floor.
  - Direct restart cases, GREEN. They were written after the production change,
    so their only RED is the direct case above:
    - `staging::a_direct_claim_interrupted_before_its_commit_publishes_once_after_restart`
    - `staging::an_uncertain_direct_publication_is_reconciled_once_after_restart`
    - Both use the shared `interrupted_publication_resumes_once_after_restart`
      helper, parameterized by `Shape`. After a restart at either side of the
      fenced commit, every accepted row is published and read back once. After
      the commit, the published identities equal the pre-restart ones.
  - Commands:
    - `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner >/dev/null && cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all --no-fail-fast -E 'test(/staging::/)'"`, 6/6.
    - The full Scribe journey binary (`--test scribe -P journey --run-ignored=all`), 65/65.
    - The Scribe lib lane (above), 459/459.
    - `mise run fmt && mise run lints` and `git diff --check` are clean.
- An unstaged predecessor loses no row (restart case found while reading
  steps 1–3):
  - RED: `staging::a_later_generation_staged_before_an_unstaged_one_loses_no_row_after_restart`
    failed at `staging.rs:212` with "every accepted row of both generations
    reads back exactly once". Only rows 50..99 read back.
    - Setup: two persistence threads let generations stage together. The
      key's first generation is held for good before it creates anything
      (`PersistenceFaults::hold_next_stage_for_test`). The second syncs its
      runs and waits for it (`wait_for_predecessor_waits_for_test`). The pod
      then restarts.
    - The first run, on one thread, never reached the second generation: the
      held job occupied the only worker (`effective_cpu=4` in the trace). Pinning
      two threads (`with_scribe_persistence_cpu_threads_for_test(2)`) was a setup
      change; no assertion changed.
  - Diagnosis:
    - **Symptom:** rows 0..49 are lost after the restart.
    - **Evidence:**
      - `member_stager.rs` wrote the runs under the member's final name and
        fsynced them before the predecessor wait (`persistence.rs`,
        `stage_member`).
      - After the restart the trace shows `staged members restored ... restored=1`.
      - `recover_key` kept the complete later member, because an absent
        predecessor sets no floor.
      - `fold_into_manifests` folded its `wal_range.max`, and replay skipped
        LSN 0 (`replay.rs:729-731`).
    - **Cause:** a complete member that never registered was
      indistinguishable from a registered one. Recovery cannot detect the gap:
      nothing durable records an absent generation, and a key's generations
      have gaps normally.
    - **Fix site:** the stage step and `ScribeHotStage::publish_member`.
    - **Diagnostician** (fresh, read-only; given command, trace and diff):
      - Same cause and fix site; the test is a valid reproduction (the
        restart aborted both workers, `aborted_persistence=2`).
      - Same root cause on other paths: recovery's discard order, folding
        before the kept entries are durable, and any predecessor that has
        written nothing yet.
      - It noted the torn-floor rule becomes redundant. It is kept: removing
        it is outside this fix.
  - Fix:
    - Runs are written to `<shard>-<generation>.pending`.
      `publish_member` renames the directory to its final name only at
      registration, after the predecessor wait, then syncs the key
      directory as before. No fsync or wait is added.
    - Recovery deletes pending directories before it parses member names.
    - Recovery discards latest generation first. Ascending order would
      reopen the hole: a crash after deleting a torn N could leave N+1 alone.
    - Recovery syncs the key directory and root entry before folding any
      kept member.
  - Mechanical deviation: the reviewer asked for an owner test.
    - The observation it asks for (both batches' rows exactly once after
      recover and replay) needs WAL replay through the Postgres fence path.
      The Scribe journey suite exercises that for real.
    - Discard order and the pre-fold sync are cited from source
      (`hot_stage.rs`, `recover_key`). Proving that against power loss needs
      a disk fault injector, which does not exist.
  - GREEN, `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner >/dev/null && cargo nextest run --locked -p vala-bifrost-redux --lib --features test-support --no-fail-fast -E 'test(/^scribe::/)' && cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all --no-fail-fast"`:
    - Scribe lib lane 460/460.
    - Scribe journey binary 68/68.
    - fmt, lints and `git diff --check` are clean.
  - TDD: PASS. The RED came before the fix.
- Batched staging fsync (step 5, REQ-027):
  - RED: `member_stager::tests::a_members_syncs_are_issued_together_and_gate_its_name`
    failed at `member_stager.rs:781` with "the run and directory syncs start
    together: Internal { detail: \"fsync a staged path: only 1 of 2 staged
    syncs started together\" }". The runs and the member directory synced
    one after another.
    - The test injects a sync probe (`MemberStager::with_sync_probe`). A
      two-party rendezvous releases only when both syncs have started, and an
      injected directory-sync failure must fail `encode_runs`. No timing is
      used; the rendezvous times out after 5 s only to fail instead of hang.
    - The final directory name must be absent before `publish_ready`, and
      present (`holds_member`) after it.
  - Fix: `MemberStager::sync_together` issues every run sync and the
    directory sync of one member at once on scoped threads, joins them all,
    and returns the first failure. A panicking sync becomes an internal
    error. Promotion to the final name still happens only after every sync
    succeeds and after the predecessor registers.
  - GREEN: the same test passes, along with the Scribe lib lane and the
    Scribe journey binary, both with the command above.
  - TDD: PASS.
- Mid-fsync-batch crash: covered by
  `staging::a_later_generation_staged_before_an_unstaged_one_loses_no_row_after_restart`.
  - The pod restarts while generation N+1's runs are synced under their
    `.pending` name and N has written nothing. A crash part-way through
    N+1's sync batch leaves the same durable state: an unnamed `.pending`
    directory and an unretired WAL.
  - Recovery deletes pending directories before it parses members, so N+1's
    rows come back from the retained WAL. All 100 rows read back once, so the
    WAL was not retired early.
  - The journey cannot tell which of the member's syncs finished. That does
    not matter, because recovery discards every pending directory.
- `memtable_budget` refusals: the runbook entry "Scribe write pressure at the
  memtable budget" (`architecture/operations/runbooks.md`) was approved by the
  maintainer.
- 8-shard re-measure after step 5:
  `WYRD_SCRIBE_SHARD_COUNT=8 mise run benchmark:l1:bifrost-writes -- --cases otlp-logs-c64`.
  - VALID at 257,443 rows/s: 8.1% below A (280,043) and 14.6% above B
    (224,566).
  - Within the 10% bound, so no further wait analysis is required.
  - Record: `target/benchmarks/l1/bifrost-writes/20261129t013339598z`. It is
    targeted, so it is not published to history.

## Verification

Ordered checkpoints preserve shared WAL → routing → independent flush → staging:

1. **Harness prerequisite (REQ-029).** Before measurements, extend the existing
   capacity harness with the skewed one-big-plus-1,000-small-tenants case and
   one-tenant × 100-tables case. Retain otlp-logs-c64 and
   otlp-logs-tenants-c64. Cover the cases and case-record/report counters,
   named “flushes by trigger and members per flush”, through
   mise run test:benchmark:l1. This verifies harness evidence integrity, not
   performance, and is not a fourth journey or a separate RED cycle.

   *Evidence (PASS).* Cases `otlp-logs-skewed` (even requests as `bench`,
   odd requests over 1,000 small tenants in turn) and `native-write-tables`
   (`bench` over 100 tables `events_ingest_000`…`_099`); `-c64` routine,
   `-c1` targeted (`cases.tsv`). A case process provisions only the tenants
   its selected steps need (`WriteOp::selected`/`WriteOp::tenants`; tenant
   setup bounded at 16 concurrent). Server counters
   `bifrost_scribe_flush_total{trigger}` and
   `bifrost_scribe_flush_members_total{trigger}` (`shards.rs::record_flush`,
   whole-shard rotation and selective seals) feed per-window case-record
   readings `flushes`, `flush_members`, `members_per_flush`, `flushes_age`,
   `flushes_size`, `flushes_pressure`, `flushes_wal_cap`
   (`query/isolated.rs`, declared in `query/mod.rs`). The sweep report table
   carries no Scribe readings today; the counters live in case records.
   Proof: `mise exec -- cargo nextest run --locked -p wyrd-testing --bin capacity`
   (116 passed, including
   `query::tests::write_selection_provisions_only_the_selected_spread`);
   `mise run test:benchmark:l1` PASS (685 s): the smoke runs
   `native-write-c1,otlp-logs-skewed-c1,native-write-tables-c1` VALID and
   asserts every window's flush readings (`tests/pg_tests.rs`).
2. **A baseline, after journey A (REQ-028).** Once shared WAL, retirement and
   cap behavior are GREEN and the tree is clean, retain batch routing and
   normal whole-shard rotation. Run the full writes sweep at 8 shards and
   1 shard; save source identity, settings and records as A before key routing.
   Do not add a toggle or substitute old per-shard WAL results.

   *Evidence (A recorded).* The tree was clean at 765d5e140 (journey A
   GREEN, batch routing, whole-shard rotation). Default settings, plus
   `WYRD_SCRIBE_SHARD_COUNT`. The commands are the two runner lines below,
   run sequentially on one host. All 12 cases are VALID in both sweeps.
   Records: `benchmarks/history/l1/bifrost-writes/20261128t053859033z-765d5e140`
   (8 shards) and `…/20261128t061730763z-765d5e140` (1 shard); they are not
   yet on `benchmark-records`. Rows/s, 8 shards vs 1 shard:

   | Case | 8 shards | 1 shard |
   |---|---|---|
   | otlp-logs-c64 | 280,043 | 304,752 |
   | otlp-logs-tenants-c64 | 165,911 | 143,705 |
   | otlp-logs-skewed-c64 | 228,985 | 177,237 |
   | otlp-spans-c64 | 315,380 | 396,348 |
   | native-write-c64 | 2,578,777 | 2,470,171 |
   | native-write-tables-c64 | 1,260,084 | 632,637 |

   Every c1 case is faster at 1 shard: for example, otlp-logs-c1 runs at
   33,763 at 8 shards and 45,230 at 1. The durable-ACK p99 for otlp-logs-c64
   is about 538 ms at 8 shards and about 406 ms at 1.
3. **B measurement, after journey B's routing half.** Repeat A's
   clean 8- and 1-shard sweeps as B before independent flush work. Compare
   otlp-logs-c64 rows/s at 8 shards, inspect Scribe.shard_wait, and obtain the
   owning shard thread's busy time from one profiled B run. Spreading is needed
   only when B is more than 10% below A and B shows shard saturation: owner
   thread near 100% busy or shard_wait occupying most request time.
   Without both loss and saturation,
   retain key routing and record the evidence. With both, return the measured
   need for conditional hot-key spreading to the maintainer before implementing
   it; do not silently expand this task. Profiled diagnostics do not replace
   clean measurements. Then complete journey B's flush half and journey C.

   *Evidence (B recorded).* The tree was clean at e918f90bb (key routing,
   whole-shard rotation). Same commands and settings as A. All 12 cases are
   VALID in both sweeps. Records:
   `benchmarks/history/l1/bifrost-writes/20261128t072916976z-e918f90bb`
   (8 shards) and `…/20261128t080607029z-e918f90bb` (1 shard); they are not
   yet on `benchmark-records`. Rows/s, B against A:

   | Case | 8 shards A → B | 1 shard A → B |
   |---|---|---|
   | otlp-logs-c64 | 280,043 → 224,566 (−19.8%) | 304,752 → 330,506 |
   | otlp-logs-tenants-c64 | 165,911 → 171,816 | 143,705 → 123,880 |
   | otlp-logs-skewed-c64 | 228,985 → 212,492 | 177,237 → 166,156 |
   | otlp-spans-c64 | 315,380 → 301,468 | 396,348 → 404,704 |
   | native-write-c64 | 2,578,777 → 2,097,845 | 2,470,171 → 2,773,642 |
   | native-write-tables-c64 | 1,260,084 → 1,905,317 | 632,637 → 635,317 |

   Loss: otlp-logs-c64 at 8 shards is 19.8% below A.

   Saturation: no. In B's otlp-logs-c64 case record (8 shards), per window:

   | Window | shard_wait p50 / p99 (ms) | Scribe phase p50 / p99 (ms) |
   |---|---|---|
   | 1 | 28.2 / 261 | 88.0 / 418 |
   | 2 | 33.2 / 322 | 110.4 / 514 |
   | 3 | 29.6 / 268 | 91.9 / 562 |

   shard_wait is about a third of Scribe time, not most of it. A's shard_wait
   p50 was 21–27 ms. What grew is `wal_append` p50, from about 3 ms to
   10.7 ms. The one table's appends now come from one shard, where
   batch-inclusive routing spread them over 8.

   Owner busy time comes from one profiled run:
   `WYRD_SCRIBE_SHARD_COUNT=8 mise run benchmark:l1:bifrost-writes -- --cases otlp-logs-c64 --profile cpu`
   (VALID, diagnostic, `target/benchmarks/l1/bifrost-writes/20261128t084343273z`).
   - Shard owners are tasks on the `wyrd-scribe-ingest` runtime, not pinned
     threads.
   - Counting on-CPU samples at 1 ms whose stack holds a `ShardOwner` frame
     gives 71.3 CPU-s over the 121.8 s capture, which includes warmup. That
     is 58.5% of one core for all 8 owners together.
   - The case has one key, so the one owning shard is at most about 59% busy.
   - The busiest Scribe ingest thread was 23% busy.
   - Sample counts agree with the record's server CPU (about 6.5 cores
     against 5.5 measured).
   - samply's `threadCPUDelta` tracks wall time here, so it was not used.

   Decision: there is loss without saturation, so the task keeps key routing.
   Hot-key spreading is not needed by this rule. At 1 shard, B is up on
   otlp-logs-c64 (+8.5%) and native-write-c64 (+12.3%). The 8-shard
   single-key loss is reported to the maintainer.
4. **Correctness and wait audit.** Complete the focused regressions, full
   test:bifrost surface proof, harness lane, format/lints, boundary checks and
   applicable read/sustained-load qualification below. Record each added/moved
   wait and its sanctioned boundary before PASS; append's WAL sync and batch
   fence remain the only foreground durability waits.

   *Evidence.*

   Wait list. Every PostgreSQL, Scribe, object-storage or Vault wait that
   this task adds or moves on the append path:

   | Wait | Where | Sanctioned boundary |
   |---|---|---|
   | One group sync covering every shard's waiting work | volume writer, `wal.rs` append + `SyncWal` | the append's WAL fsync |
   | One group fence per volume group: one transaction per tenant across every shard's part, and the next group fences only after every shard settles | `shards.rs` `fence_tenant` path, `shards/volume.rs` | the batch fence commit |
   | Refusal at the full memtable budget | `ScribeImpl::refuse_at_memtable_budget`, before any WAL or mailbox mutation | none needed: no IO or wait, a retryable refusal |

   Waits that do not apply or were removed:
   - Staging, the claim and publication fsyncs, and direct upload are
     background persistence work, after acknowledgement.
   - No PostgreSQL, object-storage or Vault wait was added to append.
   - Removed: the unowned-segment close.
   - Snapshot locks are cloned on admission past 7/8 of the budget
     (`mod.rs`, pressure seal request). That is memory work in process, not
     an IO wait.

   Removed wait, the unowned-segment close:
   - **Symptom:** a wait audit found an fsync on the append path that is not
     sanctioned.
   - **Evidence:**
     - `ShardOwner::submit_at` (`shards.rs`) built `active_paths` from its
       own buckets only.
     - `WalWriter::close_segments_if_unowned` (`wal.rs`) then trimmed,
       `sync_data()`ed and cleared the shared volume's current segment
       under the one append lock.
   - **Cause:** with one volume WAL, a segment is shared by every shard. One
     shard's flush closed the segment the others were still appending to.
     Every append waited behind that fsync, and the next append created a
     segment.
   - **Diagnostician** (Codex, read-only): confirmed the cause and the fix
     site. It recommended removing the path.
   - First fix: the close path was deleted. 8 Scribe journeys then failed.
     - Retirement never deletes a current segment, so an idle volume kept
       its last segment forever.
     - The persisted frontier never passed it, so receipt cleanup stalled
       (`write_read.rs:1228`, `recovery.rs:125`, `lifecycle.rs:940/1174/1260`).
     - Idle reclamation is required behaviour, and the journeys pin it.
   - **Diagnostician** (Codex, read-only; given the command, trace and
     diff) found two things:
     - The cause: retirement lost its only way to detach an idle segment.
     - A race: an owner's retirement runs later in the background, and it
       cleared that shard's append claim unconditionally. A stale
       retirement could therefore free a segment that holds a newer append
       still waiting to register. Deferred deletion after a rollover already
       had this race, and detaching would widen it.
   - Fix:
     - `WalWriter::delete_closed_segments_in` detaches the current segment
       when a pass releases it and `SegmentOwners::owned` reports that no
       shard holds it.
     - It takes the state lock and then the owners lock, the order append
       uses.
     - It trims the way a rollover does, which syncs only a recycled file.
     - Deletion still goes through the persisted frontier.
     - Append claims carry each shard's newest LSN in the segment.
       `ShardOwner::registered_wal_bound` bounds each retirement by the
       lowest dispatch floor of a group still writing, or by the volume's
       next LSN. A claim is cleared only below that bound
       (`WalWriter::retire_segments_below`).
     - Replay paths keep releasing whole claims (`WalLsn::END`); their
       segments belong to an earlier epoch.
   - Owner test: `wal::tests::a_stale_retirement_keeps_a_newer_appends_claim`.
     It is pure ownership logic. The interleaving cannot be reached
     deterministically from a journey. The test was written with the fix, so
     it has no RED.
   - Deleted tests, whose behaviour was removed:
     - `low_volume_current_segment_closes_when_last_bucket_detaches`;
     - `closing_an_unowned_segment_locks_only_its_own_shard`;
     - `submitting_a_generation_closes_its_unowned_segment_on_the_wal_lane`.
   - Re-expressed tests:
     - `released_segment_deletion_retries_until_it_succeeds`: the release
       now detaches the idle segment, and the failed removal retries.
     - The two replay-pin tests no longer close first.
   - Two journeys still failed after the fix. Diagnostician (Codex): each
     froze before the append's audit decision reached Scribe. The `audit_log`
     bucket then legitimately held the shared segment. An owner probe showed
     `active=[("audit_log", [".../0.wal"])]`.
     - Fix, test-only: settle the outbox (`settle_bifrost_outbox`) before the
       freeze in `recovery::variant_staging_restores_and_publishes_once` and
       `lifecycle::staged_rows_restore_and_retire_once_after_their_receipt_is_deleted`.
     - The deletion assertions are unchanged.
     - A rollover that skipped the ownership check was tried and reverted.
       It did not fix them, and it would have added new-segment creation to
       the append path.
   - TDD: NOT_APPLICABLE for the deletion, which only removes a wait. The 8
     journeys are its regression proof: they failed before the
     retirement-side detach and pass with it.

   Intermittent `key_flush::memory_pressure_freezes_the_largest_keys_first`:
   - **Symptom:** it failed in 2 of 3 full-suite runs at `key_flush.rs:359`,
     "below 7/8 … nothing freezes", with `pressure_1` frozen. It passed 6 of 6
     runs alone.
   - **Evidence:** writable plus frozen bytes were 3,694,884, above the
     3,670,016-byte threshold. The four keys held 3,288,836 bytes. The audit
     log key held about 406 KB.
   - **Cause:** the fixture filled 50/64 of the budget and left 393 KB under
     7/8. Every request's audit row lands asynchronously, so the audit key
     could pass that headroom. The relief that followed was correct.
   - **Diagnostician** (Codex): the same cause. Freezing because pressure was
     crossed is promised. "Nothing froze because writable bytes are low now"
     is not.
   - Fix, test-only:
     - The keys fill [9, 14, 8, 10] sixteenths (41/64), and the trigger
       fills to 57/64.
     - The outbox settles before the below-7/8 measurement, so the audit key
       is counted.
     - Relief stays live through setup, so every admission still checks
       pressure and freezes nothing.
     - The largest key (14/16) still exceeds the trigger key (about 640 KB)
       and the audit key.
   - Commit c08a40563.

   `test:bifrost`, first run: 7/8 lanes; three failures.

   `forge production_closeout::compaction_geometry_exact_rows_and_non_destructive_second_pass`:
   - **Symptom:** it failed on every run at `production_closeout.rs:1331`,
     "multiple inputs at the selected staging target required:
     [3881653, 1943011, 3881088, 1943011]". The staging target is 4 MiB.
   - **Evidence:** the trace shows two `encode_direct` publications from
     size-triggered freezes, followed by smaller drained members.
   - **Cause:** this is the qualification test's cause again (C, above). A
     key freezes when its raw Arrow bytes reach the target, and it encodes
     smaller. The test required at least two inputs of at least the target in
     *encoded* bytes, which `bifrost-design.md` does not promise.
   - **Diagnostician** (Codex): the behaviour complies with the authority,
     and the fix belongs in the test. The test should require several inputs
     that together exceed the declared Forge target. It should not pin a
     per-file Scribe minimum or exact sizes.
   - Fix, test-only: the assertion is now "at least two inputs, whose sum
     exceeds the declared target". The FAST profile comment no longer
     describes member-prefix assembly. The exact-row, manifest, old-object
     and second-pass assertions are unchanged.

   `forge production_closeout::empty_maintenance_restart_protects_orphans`:
   - **Symptom:** it failed once in the lane at `production_closeout.rs:2418`
     with ["Forge reconciliation failed: Scribe promotion commit was
     cancelled with unknown acceptance"]. It passed when rerun.
   - **Evidence:** the trace shows the stopping leader's
     `scribe_promotion` attempt failing at its shutdown, between "Forge worker
     stopped" and "leader term revoked".
   - **Cause:** `commit_promotion` (`forge/scribe_promotion.rs`) returns
     `Shutdown` when the stop comes before the commit is submitted, and
     returns the unknown-acceptance reconciliation error when the stop races
     the commit. That error is correct: the operation keeps its identity and
     is reconciled, never recommitted. `LeaderJourney::failures` let through
     only `Shutdown`, so whichever way the race went decided the result.
   - **Diagnostician** (Codex): the same cause. The fix belongs in the
     test's error accounting. Production must not report an unknown
     acceptance as a clean `Shutdown`.
   - Fix, test-only: `failures` also lets through the cancelled-commit error.
     Only a stop cancels a commit, so a journey that stops no node is still
     strict. The timed-out variant still fails.
   - The 8 `production_closeout::` journeys pass 8/8 on each of 6 runs.

   `oracle capacity::heterogeneous_oracles_ignore_historical_admission_rows`:
   - **Symptom:** "pool timed out while waiting for an open connection" at
     `capacity.rs:935`. It failed in 3 of 4 full oracle-binary runs, once
     with `analytical_lifecycle::pg_analytical_stale_attempt_and_sibling_graph_cannot_emit_or_cancel`.
     It passed alone, and the `capacity::` group passed 3/3 alone.
   - **Evidence:**
     - It failed during fixture setup, before either pod booted.
     - At the same instant, the six-node journey's pods timed out too.
     - A `pg_stat_activity` sampler on a full run showed 398 client
       backends against `max_connections=400`, while only one or two were
       active and none waited on a lock. That was at startup, when the four
       six-node `analytical_lifecycle` journeys ran beside their siblings.
   - **Cause:** the journey profile budgets six concurrent tests on the
     assumption of one server each (`.config/nextest.toml`). Each
     `analytical_lifecycle` journey boots six (`BifrostClusterSpec::six_capacity`),
     and each server opens its own pools. Together they exhausted Postgres
     connections, and SQLx retries `too_many_connections` until its
     acquire deadline. The pool config, the fan-out and the scheduling are
     unchanged against `main`.
   - **Diagnostician** (Codex): the same cause, at the nextest journey
     profile. It proposed reserving every slot for each oracle journey.
     The narrower fix below targets only the six-server journeys.
   - Fix: a journey override gives the four `analytical_lifecycle::`
     journeys `threads-required = 3`. At most two of them run at once, and
     nothing else runs beside them.
   - Result: the full oracle binary passes 70/70; the peak was 291
     connections, and the run took 366 s against 356 s before.

   `test:bifrost`, second run: 7/8 lanes. Every Rust lane passed. The one
   failure was TypeScript:

   `verifier-building-blocks.test.ts` "benchmark heap capture holds real
   conversion work":
   - **Symptom:** `:578`, "the sampling profile holds allocations: expected 0
     to be greater than 0". It passed in the first lane run and 5/5 alone.
   - **Cause:** `Heap.start` (`tests/profile/verification-driver.mjs`) left
     V8's sampling interval at its default. V8 samples about once per 32 KiB
     allocated, at random intervals, so one verification can record no
     sample. The helper's comment claimed it sampled every allocation.
   - **Diagnostician** (Codex): the same cause, at `Heap.start` and this
     test. It said to keep the benchmark driver's default and not to retry or
     serialize the lane.
   - Fix, test-only: `Heap.start` takes an optional sampling interval and its
     comment is corrected. This test samples every byte. The benchmark
     driver is unchanged.
   - Result: the TypeScript lane passes 23 files, 210 tests (3 skipped), and
     the test alone passes 3/3. `ts:typecheck` and `ts:format` are clean.

   With that fix, `test:bifrost` passes every lane:
   - Rust lanes pass as follows: Scribe journeys 67 plus 1 skipped, oracle
     70, forge 24, server 66, mcp 52, otlp 21, and
     `test:bifrost:integration:redux` 1099.
   - The other lanes pass too, including Python (228 passed, 2 skipped)
     and TypeScript (above).
   - The test fixes are in commits 234773622 and ba2c8d0b1, plus the
     TypeScript heap-capture fix.

   Runs:
   - `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner >/dev/null && cargo nextest run --locked -p vala-bifrost-redux --lib --features test-support --no-fail-fast -E 'test(/^scribe::/)' && cargo nextest run --locked -p wyrd-testing --test scribe -P journey --run-ignored=all --no-fail-fast"`
     passes: Scribe lib 459/459, Scribe journeys 68/68.
   - A second run of `-E 'test(/key_flush::|recovery::|lifecycle::/)'`
     passes 23/23.
   - The stranded-claim regression (Runners command) passes.
   - `mise run check:deps`, `mise run check:tenant-isolation`, `mise run fmt`,
     `mise run lints` and `git diff --check` are clean.
5. **Closeout sweep.** The maintainer runs the full clean writes
   sweep as the last required execution step. Compare with the newest matching
   experiment/host record in benchmarks/history/, recording the effect of
   tenant/table shape and remaining uniform-key cost without a new threshold.
   Retain improvement beyond observed variation and single-client, CPU and read
   regression protections. All cases must be VALID; VALID alone is insufficient
   to prove improvement. Mixed or inconclusive evidence leaves performance
   pending. Recording and reviewing evidence may follow.

   *Precondition diagnosis (repetition drift), before the sweep:*
   - **Symptom:** in many-key c64 write cases, per-repetition rows/s
     differs across the three measured repetitions; single-key and c1 cases
     stay within 5%. Ratios r3/r1 over sweeps 20261128t061730763z,
     20261128t072916976z and 20261128t080607029z:
     - `native-write-tables-c64`: 1.30, 1.91 and 1.71;
     - `otlp-logs-tenants-c64`: 1.15, 1.39 and 1.33;
     - `otlp-spans-c64`: 1.19, 1.28 and 1.12.

     A targeted `mise run benchmark:l1:bifrost-writes -- --cases
     native-write-tables-c64` (record 20261129t121925851z) gives 1.380M,
     1.153M and 1.622M rows/s.
   - **Evidence:** the server's `/benchmark/snapshot` was sampled every 2 s
     during that run.
     - **Warmup:** the memtable sits at the pressure ceiling, and every flush
       is pressure-triggered. Ingest runs at about 3.6M rows/s while staging
       grows from 272 to 3,253 MiB with zero published files.
     - **About 36 s:** publication starts. Mean WAL fsync goes from about
       110 ms to 400–500 ms, and ingest falls to about 1M rows/s.
     - **Repetitions:** staging drains from 3.4 GiB to 0.9 GiB, and
       published files per repetition go 44, then 66, then 97. The repetitions
       therefore measure three different background states.
   - **Cause** (Codex diagnostician, read-only; the prompt gave command,
     trace and diff only):
     - The write setup starts an empty server and returns without
       conditioning the pipeline (`query/isolated.rs:812`).
     - The shared L1 clock runs a fixed 30 s warmup straight into three
       measurements (`experiment.rs:220`, `experiment.rs:2625`).
     - Under many-key pressure, keys freeze below target
       (`scribe/mod.rs:1814`) and become staged members
       (`persistence.rs:2333`). These publish only at the raw-byte target or
       at staging dwell (`persistence.rs:983`, `assembly.rs:1099`). The
       parquet experiment sets that dwell to 30 s
       (`query/mod.rs:166` `PARQUET_ENV`).
     - Every key starts empty at the same instant, so the first dwell wave
       lands at the start of repetition 1. Its backlog drains through the
       repetitions.

     Pressure freezing, dwell assembly and durable staging match
     `architecture/bifrost-design.md`. No Scribe defect is shown. The
     defect is that the harness treats elapsed warmup as steady state.
   - **Fix site:** the shared `Isolated` write lifecycle, before measured
     repetitions. It serves every write case, so no per-case fix.
   - **Fix:** the writes experiment's staging dwell (`PARQUET_ENV`) is now
     10 s. The first synchronized wave and its drain now fall inside the
     30 s warmup, and publication runs continuously after it.
     - The shared L1 case clock is unchanged. `benchmarks/README.md` fixes
       it for every category, and `Declaration` validity enforces it.
     - The limits text, the `main.rs` limits assertion and
       `benchmarks/README.md` now state 10 s.
     - Ruled out: fresh WAL segments. A segment-directory watch shows
       recycled segments in use before repetition 1.
   - **Fix evidence** (`--allow-dirty` trials, 10 s dwell; r3/r1, against
     the 30 s ratios above):

     | Case | Trial records | r3/r1 |
     |---|---|---|
     | `native-write-tables-c64` | 20261129t130439740z, then 20261129t131447876z | 1.06, 0.96 |
     | `otlp-logs-tenants-c64` | 20261129t130439740z, 20261129t131142182z, then 20261129t131447876z | 1.30, 0.99, 1.09 |
     | `otlp-spans-c64` | 20261129t131447876z (387k, 557k, 420k rows/s) | 1.09 |

     None rises monotonically. Spans keeps window-to-window variance. The
     change alters the experiment, so the A and B records (30 s dwell) are
     not like-for-like comparisons for the closeout sweep.

   *Closeout evidence (performance FAIL for many tenants).* The remaining drift was
   resolved in TASK-004-R1 Part 2.
   - **A re-run:** A was re-run at 10 s dwell as `765d5e140` +
     `64b7f8b25` (commit `85676d9f1`), from a clean worktree, using the
     two runner lines. All 12 cases were VALID in both:
     - 8 shards: `20261129t155415635z-85676d9f1`;
     - 1 shard: `20261129t162844933z-85676d9f1`.
   - **Closeout sweep:** `mise run benchmark:l1:bifrost-writes`, run on a
     clean tree at `05e951243`. Settings are the defaults: 8 shards, the
     writes experiment's 10 s dwell, no overrides, and only
     `WYRD_METRICS_BENCHMARK_SNAPSHOT=1` in the server environment. All 12
     cases are VALID. Record: `20261129t170327902z-05e951243`.
   - **Records:** all three are under
     `benchmarks/history/l1/bifrost-writes/` and on local `benchmark-records`.

   The table compares the closeout with the newest matching record, A at
   8 shards. Rows/s are in thousands with repetitions in brackets; CPU is
   server ms per 1k rows; p99 is durable ACK in ms.

   | Case | A rows/s (reps) | Closeout rows/s (reps) | Δ | CPU A → closeout | p99 A → closeout |
   |---|---|---|---|---|---|
   | otlp-spans-c1 | 30.4 (31, 31, 30) | 29.4 (29, 30, 29) | −3% | 20.5 → 19.5 | 46 → 43 |
   | otlp-spans-c64 | 325 (297, 334, 345) | 390 (381, 363, 425) | +20% | 24.0 → 22.5 | 353 → 282 |
   | otlp-spans-1k-c1 | 22.1 (23, 21, 22) | 22.8 (23, 22, 23) | +3% | 36.0 → 30.8 | — |
   | otlp-spans-1k-c64 | 228 (218, 240, 228) | 265 (256, 277, 261) | +16% | 52.5 → 43.7 | 457 → 297 |
   | otlp-logs-c1 | 31.4 (31, 31, 32) | 30.9 (31, 31, 30) | −2% | 18.5 → 15.0 | — |
   | otlp-logs-c64 | 213 (229, 199, 213) | 339 (296, 355, 365) | +59% | 23.1 → 20.6 | 733 → 295 |
   | otlp-logs-tenants-c1 | 21.2 (20, 22, 22) | 21.9 (21, 23, 22) | +3% | 77.6 → 45.1 | — |
   | otlp-logs-tenants-c64 | 183 (186, 176, 185) | 173 (165, 181, 173) | −5% | 35.9 → 28.2 | 448 → 465 |
   | otlp-logs-skewed-c64 | 225 (229, 223, 224) | 178 (194, 173, 166) | −21% | 30.4 → 36.2 | 313 → 400 |
   | native-write-c1 | 641 (535, 736, 651) | 964 (854, 1019, 1019) | +50% | 1.08 → 0.61 | 117 → 67 |
   | native-write-c64 | 2,348 (1957, 2528, 2560) | 2,326 (2524, 2338, 2117) | −1% | 1.52 → 0.86 | 1494 → 342 |
   | native-write-tables-c64 | 1,158 (1079, 1075, 1320) | 2,902 (2898, 2935, 2874) | +151% | 1.79 → 1.85 | 1030 → 786 |

   - **Improvement beyond observed variation:** the repetition ranges do
     not overlap for:
     - otlp-spans-c64, otlp-spans-1k-c64 and otlp-logs-c64;
     - native-write-tables-c64.

     native-write-c1 also improves. As TASK-004-R1 records, its rows/s
     follows WAL fsync latency, and earlier records spread from 0.82 to 1.38
     in r3/r1, so its gain is not counted.
   - **Tenant/table shape:** spreading rows over 100 tables gains the most:
     native-write-tables-c64 runs 1.25× the single-table case, where A ran
     0.49×. Spreading over tenants does not gain:
     - otlp-logs-tenants-c64 is −5%, with repetitions overlapping A's;
     - otlp-logs-skewed-c64 is −21%, its repetitions below A's range, with
       19% more CPU per row and a 400 ms p99.

     skewed-c64 varies widely across records. Its repetitions ranged from
     147k to 245k rows/s over 20261128's records, and A at 1 shard gave
     188/189/183k. The regression against A at 8 shards is likely but not
     established.
   - **Remaining uniform-key cost:** B's 8-shard single-key loss
     (otlp-logs-c64 −19.8% A → B) is gone. The closeout is +59% over A at
     8 shards and +17% over A at 1 shard (288.7k). A many-tenant logs key
     set still runs at about half the single-key rate: 173k and 178k against
     339k. It also costs 37–76% more CPU per row. No threshold is applied.
   - **Single-client protection:** holds. Every OTLP c1 case is within
     ±3% of A with overlapping repetitions, and its CPU per row is lower.
   - **CPU protection:** CPU per row is lower in 10 of 12 cases. It rises
     3% in native-write-tables-c64 and 19% in otlp-logs-skewed-c64.
   - **Read protection:** not measured. The writes sweep has no read case,
     and this task ran no read benchmark.
   - **Verdict: FAIL.** The redesign's throughput objective is that spreading
     writes over many tenants or tables does not cut throughput. It holds for
     tables: 100 tables run at 1.25× a single key. It fails for tenants:
     100 tenants run at 0.51× and the skewed tenant mix at 0.52×, both no
     better than A, and skewed is 21% slower. Read regression protection was
     not measured.
   - **Suspected cause (not yet measured):** `shards.rs::fence_group` commits
     a group's fences one tenant at a time. Each tenant awaits its own
     `postgres.tenant_conn(tenant)` transaction in turn. With two WAL group
     slots (REQ-014), the next group cannot fence until those serial
     per-tenant transactions finish. Many tables in one tenant need one
     transaction, which matches tables passing and tenants failing.
     `architecture/bifrost-design.md:844` keeps fences per tenant and group,
     so one cross-tenant transaction is outside the approved design.

### Runners

Run Cargo-backed checks sequentially. No commands in this section have been
executed by this plan. For newly added tests, record their actual exact nextest
commands in their scenario before RED; do not invent test names now. Use the
existing Postgres setup wrapper for dependency-backed focused tests.

The existing stranded-claim regression is in staging_runtime.rs::pg_tests:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p vala-bifrost-redux --lib -P journey --run-ignored=all -E 'test(=scribe::staging_runtime::pg_tests::a_claim_stranded_in_publishing_publishes_after_restart)'
```

Focused owner runners are mise run test:bifrost:integration:redux and
mise run test:bifrost:journey:scribe. Completed correctness uses mise run
test:bifrost, including the existing language and MCP/HTTP surfaces. Run
mise run test:benchmark:l1 for changed case/record/report machinery, mise run
fmt and mise run lints, and the affected dependency/tenant boundary checks
mise run check:deps and mise run check:tenant-isolation. Run git diff --check
and inspect the final diff. No broad gate or unrelated benchmark is required.

The design's bench:l1:bifrost-writes spelling refers to the existing canonical
mise task benchmark:l1:bifrost-writes. Use these full sweep commands at A and B,
with the same settings and host, separately and sequentially:

```sh
WYRD_SCRIBE_SHARD_COUNT=8 mise run benchmark:l1:bifrost-writes
WYRD_SCRIBE_SHARD_COUNT=1 mise run benchmark:l1:bifrost-writes
```

The one diagnostic B run uses the supported --profile cpu flag after --.
Inspect benchmark:l1:bifrost-writes -- --list-cases before selecting any
existing case; no synthetic selectors or new routing mode. The final closeout
command is mise run benchmark:l1:bifrost-writes on a clean tree with the
qualification settings recorded. Never substitute --allow-dirty, partial
coverage or profiling for that full VALID run.
