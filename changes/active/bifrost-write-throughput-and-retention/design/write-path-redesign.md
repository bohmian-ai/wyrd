# Scribe write path: shared WAL, key-routed shards, per-key flush

Status: finalized. This supersedes `staging-fsync-reduction.md`, whose two
lifecycle options only trimmed the cost of each member. This note removes the
cause of having so many members.

## Problem

Scribe write throughput falls as the number of tenants and tables grows, and
SaaS traffic is many tenants by many tables. A single shard is limited by how
many flushes the device can complete. Adding shards splits group commit
without adding flush capacity.

Measured on one host (KC3000 NVMe, ext4), using the `otlp-logs` fixture:

| Run | Case | rows/s | ms per 1k rows | Stage fsyncs per window | Staged members outstanding |
|---|---|---:|---:|---:|---:|
| `20261128t002832853z` | otlp-logs-c64 (1 tenant) | 266.5k | 25.5 | — | 36 |
| `20261128t002832853z` | otlp-logs-tenants-c64 (100 tenants) | 125.9k | 54.7 | — | 1,205 |
| `20261127t233909120z` | 1 tenant, profiled | — | — | 551 | — |
| `20261128t010105177z` | 100 tenants, profiled | — | — | 17,724 | — |

At 100 tenants, stage fsyncs per window grow 32× (about 58× per row). WAL p50
rises from 27.9 to 50.2 ms, and CPU per row from 25.8 to 48.5 µs. The CPU
growth is in work done per member:

| Bucket (ms per 1k rows, perf runs `20261128t011652018z` and `20261128t011325919z`) | 1 tenant | 100 tenants |
|---|---:|---:|
| Member encode | 1.84 | 9.15 |
| `fence_tenant` | 0.10 | 2.64 |
| Claim assemble | 1.69 | 3.93 |
| Variant sample layout | 0.85 | 2.57 |
| Preflight | 0.08 | 1.47 |
| `persist_generation` | 0.02 | 1.40 |
| Memory accounting | 0.91 | 2.01 |
| OTLP decode | 5.91 | 6.42 |

### Root cause (verified in code)

- **Rotation is shard-wide.** When any generation trigger fires (WAL bytes,
  memtable bytes, or age), `rotate_active_generation` freezes every non-empty
  bucket as one cohort. A key that holds a few KiB becomes a member alongside
  a key that holds hundreds of MiB.
- **Per-key controls can only seal earlier.** `seal_key_early_seal_bytes` and
  `seal_key_max_age` cannot hold a small key open past a shard rotation
  (`geometry.rs` `check_derived`). The only caller of
  `SealTriggerReason::Size` is a test.
- **Routing spreads every key.** The route hashes tenant, table and
  `wyrd_batch_id`, so each shard holds its own bucket of every key and
  freezes its own member of it. Members multiply by the shard count.
- **Each member is expensive.** About 9.4 counted fsyncs, a `record` file
  rewritten at each lifecycle state, and its own encode, preflight and
  assembly work.
- **WAL per shard.** Each shard syncs only its own WAL. More shards mean more
  syncs for each acknowledged request (architecture: "Shards and hierarchical
  ownership").

## Desired outcome

Throughput depends on how many bytes arrive, not on how many tenant and table
keys they spread over. Specifically:

1. 1 tenant × n tables, and the skewed n × n case, keep throughput within the
   single-key result.
2. Uniform n × n loses less than it does today, because each member costs
   fewer fsyncs and less work.
3. Adding shards adds CPU capacity without splitting group commit.

Afterwards we can answer: how much throughput does a new tenant or table cost?
And does one hot key need more than one shard?

## Constraints and non-goals

- Durable ACK stays the same: a WAL sync plus the batch fence commit. No new
  PostgreSQL wait on the hot path.
- Portable fsync only. No `syncfs` (macOS lacks it), and no
  platform-specific I/O.
- Acknowledged evidence survives a VM or host crash. We do not copy
  OpenObserve's default of fsync off.
- Production object storage is GCS, S3 or Azure. Local disk holds only the WAL
  and staging.
- Non-goal: changing the hot object target, Forge, Oracle live-tail reads, or
  the shape of `file_list`.

## Proposed implementation

### 1. One WAL per data volume, shared by all shards

This is RocksDB's model: column families share one WAL.

- **Group commit.** Shards hand encoded SLICE and COMMIT records to the
  volume's single WAL writer. One sync acknowledges every shard's waiting
  group.
  - Today's two-slot pipeline moves from each shard to the writer.
  - Fences stay per tenant and per group, as today.
- **Retirement.** Each key records the earliest WAL position it has not yet
  flushed. A segment is deleted once the minimum of those positions passes it.
- **WAL cap.** When total WAL bytes exceed the cap (`WYRD_MAX_FILE_SIZE_ON_DISK`
  rescoped, or a replacement setting decided in the spec), only the keys that
  pin the oldest segment are flushed. This bounds disk use and replay time.
- **Several volumes.** One WAL per volume. Single volume first; several only
  when a deployment asks for it.
- **Why a new component.** Per-shard WALs cannot be coordinated so that one
  sync covers several shards. The existing writer pipeline is reused, not
  duplicated.

### 2. Shards are CPU partitions, routed by key

- The route becomes `hash(data_tenant_id, canonical_table)` modulo the shard
  count. One key has one memtable on one shard.
- Retries still use the recorded shard. Replay still maps a recorded shard onto
  the running count.
- Shard count follows cores, not disks.
- **Cost.** One key's decode, insert, sort and encode are limited to one
  shard's CPU. The hot-key test below decides whether that matters.

### 3. Each key flushes on its own

A key freezes on the first of these triggers. Whole-shard rotation is removed.

| Trigger | Model |
|---|---|
| Its own bytes reach the target | OpenObserve's per-writer rotation |
| Its own age reaches the dwell (default 600 s) | OpenObserve's `max_file_retention_time` |
| Memory pressure: flush the largest keys first | RocksDB's write buffer manager |
| WAL cap: flush the keys that pin the oldest segment | RocksDB's `max_total_wal_size` |

Memory admission stays as it is (`ScribeAdmission`). A key's memtable no longer
waits on any other key.

### 4. Staging and publish

- **Direct upload.** A frozen key that is already at the hot object target is
  encoded and uploaded as its own claim, with no local run and no merge.
- **Small members.** These become one sorted Parquet run each. The member's
  facts go in the Parquet footer key-value metadata, and the separate `record`
  file goes away. Members of one key still merge at publish.
- **Claim state.** Kept in one durable claim record per claim, written when the
  claim forms and when its commit lands. This replaces four per-member
  rewrites. Reconciling against `file_list` still settles a publication whose
  outcome is uncertain, keyed by `publication_operation_id`, which comes only
  from the claim id.
- Recovery joins claim records to runs.
  - A run named by no claim is `Ready`.
  - A claim without a commit is resumed under its original identity, as
    `a_claim_stranded_in_publishing_publishes_after_restart` does today.

### 5. fsync policy

| Write | fsync | When |
|---|---|---|
| WAL group | yes | before the ACK. This is the only fsync on the hot path. |
| Staged runs and their directories | yes, issued together | once, before the WAL segment they replace is retired |
| Claim record | yes | at claim and at commit |
| Anything else | no | — |

## Behaviour by traffic shape

| Shape | Keys | What drives throughput |
|---|---|---|
| 1 tenant × n tables | n | Busy tables flush large members or upload directly. Quiet tables flush by age. One WAL keeps group commit whole. |
| n × n, skewed (typical SaaS) | up to n² | Big keys flush big. The tail adds about (tail keys ÷ dwell) small members per second, regardless of how fast the big tenants write. |
| n × n, uniform (the 100-tenant bench) | n² | Member size is limited to memory ÷ keys. The gain comes from the lower cost of each member. |

## Hot-key test (decides hot-key spreading)

**Question.** With key routing, does one key saturate its shard, so that a
single-table tenant gets less throughput than batch routing gives it?

**Case.** `otlp-logs-c64` already is the single-key case: one tenant, one
table, one hourly partition.

**Method.** A sequenced A/B with no routing toggle, because a toggle is a
setting nobody would keep.

1. Land step 1 (shared WAL) with batch routing. Run
   `WYRD_SCRIBE_SHARD_COUNT=8 mise run bench:l1:bifrost-writes` on a clean
   tree, plus the same run at 1 shard. This is A.
2. Land step 2 (key routing). Repeat both runs. This is B.

**Observation.**

- rows/s for `otlp-logs-c64`, A against B, at 8 shards.
- `Scribe.shard_wait` from the write profile.
- Busy time of the owner thread on the key's shard, from one profiled run of B.

**Decision rule.** Add hot-key spreading only if B's 8-shard throughput on
`otlp-logs-c64` is more than 10% below A's, and B shows the key's shard
saturated: its owner thread near 100% busy, or `shard_wait` making up most of
the request time. Otherwise key routing stays as it is, and the measurement is
recorded as the evidence.

**If spreading is needed.** A key whose admitted rate exceeds one shard's
measured capacity spreads over k shards by batch id. Only that key multiplies
its members, by k, and its members are large anyway. This is out of scope
until the test says otherwise.

**Unit test (in the owning module).** Every batch of one (tenant, table) routes
to the same shard, and a retry keeps its recorded shard.

## Verification

- **Existing cases.** `otlp-logs-c64` and `otlp-logs-tenants-c64`.
- **New bench cases:**
  - one big tenant plus 1,000 small ones (skewed);
  - one tenant × 100 tables.
- **Case records.** Record rotations by trigger and members per rotation, so
  the member count is measured rather than estimated.
- **`test:bifrost`.** Crash recovery across: WAL retirement against the
  minimum unflushed position; a claim record without a commit; runs named by no
  claim; and a run whose fsync batch was cut by a crash before WAL retirement.
- **PASS.** The wait list (no wait added or moved beyond the WAL sync and the
  fence), plus a full clean `bench:l1:bifrost-writes` compared with the newest
  record in `benchmarks/history/`.

## Decisions and alternatives

| Decision | Status |
|---|---|
| Shared WAL per volume, key routing, per-key flush, direct upload, claim record, batched staging fsync | proposed; user agreed to the recommendation |
| Hot-key spreading | deferred to the hot-key test |
| Claim straight into `Publishing` (earlier option 1) | superseded by the per-claim record |
| Drop the member-dir fsync after runs | rejected: POSIX does not order it, and recovery fails closed |
| fsync off (OpenObserve default) | rejected: acknowledged evidence would be lost on a VM crash |
| `syncfs` | rejected: not portable |

## Standards conflicts (SPEC_REVISION_REQUIRED)

These sections of `architecture/bifrost-design.md` change. None is edited
until the spec revision is approved.

- **"Shards and hierarchical ownership":**
  - the routing key;
  - "Each shard owns … its own WAL stream";
  - the paragraph on per-shard sync;
  - the rule "Each shard rotates its WAL and memtable together".
- **The size-boundary table:** the WAL segment and active shard generation
  rows.
- **"Append, rotation, and staging":**
  - "Rotation freezes each nonempty bucket independently";
  - the monotonic member lifecycle;
  - "The shared cohort WAL retires only after every member reaches that
    boundary".

## Settled questions

- Sizes and defaults. No new setting. Ratios follow OpenObserve (the budget
  holds four full keys) and RocksDB (the WAL cap is four budgets, as
  `max_total_wal_size` defaults to 4 × total memtable capacity).

  | Setting | Meaning | Default |
  |---|---|---|
  | Per-key size target | the hot object target | 512 MiB (unchanged) |
  | `WYRD_MAX_FILE_SIZE_IN_MEMORY` | pod-wide memtable budget | 2 GiB (was 512 MiB per shard) |
  | Memory-pressure flush | flush the largest key first above this | 7/8 of the budget (1.75 GiB) |
  | Write refusal | retryable pressure at this level | the full budget (2 GiB) |
  | `WYRD_MAX_FILE_SIZE_ON_DISK` | total WAL cap per volume | 4 × the budget (8 GiB) |
  | Per-key age | dwell | 600 s (unchanged) |

  Startup refuses a budget below 4 × the per-key target. An explicit
  `WYRD_MAX_FILE_SIZE_ON_DISK` overrides the derived cap.
- Delivery order: shared WAL, then key routing, then per-key flush, then
  staging. The WAL lands first so the hot-key A/B has its baseline.

## Handoff

Finalized and ready for `$wyrd-spec`. The user asked for one task covering
the whole redesign, delivered in the order above.
