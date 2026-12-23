**PARTIALLY CONFIRMED.** The global locks span filesystem IO, and WAL retirement can directly stall ACK dispatch. However, **“N manifest writes per claim” is conditional, global-lock saturation is unmeasured, and the claimed claim-budget → visibility/memory dependency is incorrect.** The strongest supported hypothesis is intermittent retirement stalls amplified by shard-owner serialization.

All three records are `VALID`, clean, and match current HEAD `ab96d77…`. No files were changed.

**1. Lock audit**

Paths below are under `crates/vala/vala-bifrost-redux/src/scribe/`.

| Claim | Finding and steady-state call path |
|---|---|
| `ADVANCE_GUARD` spans fsync | **Confirmed.** `advance` and `advance_safe_segment` hold it through manifest read/modify/write. `write_atomic` performs file fsync, rename, directory fsync. [manifest.rs:180](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/manifest.rs:180), [manifest.rs:115](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/manifest.rs:115). |
| N manifest writes per claim retirement | **Not generally true.** `retire_members → retire_all → fold_into_manifests` writes once per **distinct shard represented by surviving claim members**, not every configured shard. The loop is sequential even without the global mutex. [hot_stage.rs:589](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/hot_stage.rs:589). |
| Global `frontiers` spans IO | **Confirmed.** `retire_segments → delete_closed_segments → cover_released` holds it through segment-header reads, initial manifest reads, and `advance_safe_segment`. Manifest writes occur only when a contiguous frontier advances—not for every retired member. [wal.rs:3115](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/wal.rs:3115). |
| Global `free_segments` spans IO and blocks append | **Confirmed, conditionally.** Retirement holds it across rename and directory fsync when recycling into a pool with fewer than two files. Append takes it while holding its shard state, **only when opening a segment**. The append-side guard is released before create/recycle IO. [wal.rs:3208](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/wal.rs:3208), [wal.rs:3273](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/wal.rs:3273). |
| Retirement locks every shard; close holds state across fsync | **Confirmed with qualifications.** Retirement acquires state locks **one at a time**, releasing each before manifest/deletion IO. It can nevertheless wait behind another shard’s append/close. Close holds its own state across trim and `sync_data`, but `sync_data` skips the syscall when already covered. [wal.rs:3068](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/wal.rs:3068), [wal.rs:2172](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/wal.rs:2172), [wal.rs:1867](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/wal.rs:1867). |

**2. Corrected measurements and saturation estimate**

`mdiff.py` differences counters but reports **after-only cumulative histograms**. Gauge peaks are also historical; the claim peak was already 20 before repetition 2. Furthermore, `stage_fsyncs_total` counts staged-file/directory syncs, **not manifest syncs**.

Subtracting histogram buckets gives:

| Repetition 2 | 1 shard | 4 shards | 8 shards |
|---|---:|---:|---:|
| Snapshot interval | 30.18 s | 30.40 s | 30.46 s |
| Published claims/s | 3.68 | 3.68 | 2.72 |
| Generation memory retirements/s¹ | 5.90 | 7.24 | 5.58 |
| WAL fsync mean | 19.8 ms | 24.1 ms | 31.0 ms |
| WAL-lane job maximum | 807 ms | 2,747 ms | 8,074 ms |
| WAL append maximum | 67 ms | 78 ms | 86 ms |
| `visibility_ack` p99 | 537 ms | 738 ms | 1,862 ms |
| Durable ACK p99² | 565 ms | 2,668 ms | 8,200 ms |

¹ A workload-rate proxy, **not a count of frontier writes or recycled segments**.  
² From each engine record’s repetition metrics, rather than cumulative snapshots.

A conditional calculation illustrates plausibility: assuming every claim contains all shards gives approximately **3.68 / 14.7 / 21.8 manifest acquisitions/s**, excluding frontier updates. Saturation would require average holds of **272 / 68 / 46 ms** respectively.

But that assumption is unverified. Newly registered members run at only **6.13 / 7.66 / 5.61 per second**; sustained folding cannot indefinitely exceed member throughput. Nor can WAL `fdatasync` latency substitute for manifest file-plus-directory fsync latency. **The supplied counts cannot establish lock utilization.**

Also, 8-shard ACK p99 is **8.77 / 8.20 / 0.47 seconds** across repetitions. That supports intermittent congestion; it contradicts treating the configuration as uniformly saturated.

**3. How the stall reaches ACKs**

The direct dependency is:

`FlushExpired control command → retire_committed → await RetireWal → global locks/filesystem IO`

The shard processes that command while its group pipeline is idle and cannot dispatch queued writes until it returns. `Scribe.shard_wait` measures time from preparation until group start, so this delay lands there. Persistence completions also wait for the same owner, increasing `visibility_ack`. [shards.rs:1530](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/shards.rs:1530), [shards.rs:2735](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/shards.rs:2735), [shards.rs:4142](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/shards.rs:4142).

**Inference:** the 8.07-second WAL job, versus sub-300-ms append/group-sync operations, strongly implicates retirement or close work. Existing lane metrics lack operation labels, so they cannot identify the responsible lock.

The proposed indirect chain needs correction:

- Claim settlement does wait for member retirement, so slow manifests can retain claim slots.
- **Generation staging does not wait for claim publication.**
- Generation memory ownership is released **before** awaiting WAL retirement.
- `persistence_publication_seconds` measures generation staging latency, not complete claim publication.

See [persistence.rs:2210](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/persistence.rs:2210) and [shards.rs:2719](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/shards.rs:2719).

**Other candidates**

- **Postgres fences:** shared database resource, but repetition-2 fence means improve **5.56 → 4.64 → 2.37 ms**. They do not explain the multi-second tail.
- **Advisory commit gate at 13196:** test-only fault injection, not production serialization.
- **Assembly mutex:** shared, but `register_member` performs durable publication before acquiring it; the observed registration latency is not a mutex-hold measurement. [staging_runtime.rs:380](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/staging_runtime.rs:380).
- **Drivers/pools:** lifecycle scanning and publication use separate tasks; publication drives concurrent claims. WAL workers are `max(configured, shard_count)`, hence eight at eight shards. Low lane wait excludes long executor-queue waits, **not permit waits**, because timing starts after permit acquisition. [execution_lanes.rs:2372](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/execution_lanes.rs:2372).
- **Memory/CPU:** admission can refuse under shared pressure, but these repetitions report zero busy retries. CPU-pool saturation is unproven. Smaller groups are another demonstrated cost: mean requests/group falls **29.3 → 5.66 → 3.37**, reducing fsync amortization.

**4. Why one shard leaves cores idle**

Global cross-shard contention cannot explain that by itself. One shard has a bounded two-group pipeline, serial WAL writing, ordered fencing/ACKs, and synchronous lifecycle barriers. At one shard, group cycle averages **43.4 ms**, including approximately **20 ms sync** and **5.6 ms fence**. Closed-loop clients stop supplying work while awaiting ACKs. Idle cores therefore fit an IO/coordination-limited pipeline without requiring a globally saturated lock.

**5. Smallest corrective direction and proof**

Remove **cross-shard IO serialization at its owner**: serialize manifest read/modify/write per shard/path, partition frontier ownership likewise, and reserve/publish free-pool entries under short locks with filesystem IO outside the shared map lock. Preserve same-manifest exclusion, monotonic frontiers, and crash-safe recycling. Changing `ADVANCE_GUARD` alone leaves the global frontier bottleneck intact.

Before claiming this fixes the benchmark, measure:

- WAL jobs by operation, including permit wait.
- Wait/hold time for manifest, frontier, free-pool, and shard-state locks.
- Actual manifest writes and distinct shards per claim.
- Shard control-command duration correlated with queued-write delay.

Then repeat clean 1/4/8-shard runs. The hypothesis is proven only if long retirement jobs contain matching lock waits, and removing that contention reduces those stalls and ACK tails. **Fewer busy cores alone is not proof of shared-lock serialization.**