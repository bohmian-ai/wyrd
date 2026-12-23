**The avoidable serialization is physical WAL retirement running inside the shard’s request-serving actor.** Retirement then enters process-wide locks held across filesystem IO. Fix that dependency first; changing only the manifest mutex leaves requests waiting on retirement.

The ordinary one-shard throughput ceiling has a separate, intentional cause: only one group writes and syncs at a time. More shards reduce sync amortization while exposing the retirement coupling.

**Request-to-ACK path**

Paths below are under `crates/vala/vala-bifrost-redux/src/`, except the server handler.

1. Server [`grpc/otlp.rs:864`](/home/thorrester/Documents/GitHub/wyrd/crates/wyrd/wyrd-server/src/grpc/otlp.rs:864): preflight and reserve decode memory → `LogsExportUnary::call:787`: decode → `DecodedLogs::prepare` → `Gate::prepare_log_input` (`gate/mod.rs:1049`): authorization, attribution, Arrow projection. Initial protobuf decode/projection runs in the request future, **not** the ingress Rayon pool.
2. `Gate::dispatch_prepared → dispatch_export → dispatch_canonical` (`gate/mod.rs:957,1098`): logical digest/batch identity → `ScribeImpl::ingest_frame` (`scribe/mod.rs:1955`).
3. [`ingress.rs:695`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/ingress.rs:695): `prepare_and_dispatch_under → admit_transport_frame`: definition resolution, clock, memory/item reservation, shard assignment → `prepare_admitted_rows`: ingress-pool decode/stamping → `preprocess`: ingress-pool partition/encoding → charge prepared memory.
4. `ScribeShardRuntime::try_send` (`shards.rs:1333`) hashes tenant/table/batch and uses **nonblocking** mailbox `try_send`. The request awaits its own `durable_rx` (`ingress.rs:818`).
5. Owner scheduler → `dispatch_next → start_group → write_and_sync`. `write_and_sync_commits` (`shards.rs:5110`) appends COMMIT records, then syncs every touched segment through `ScribeWalIoPool::submit → execute_wal_io → WalSegment::sync_data` (`execution_lanes.rs:2372,2555`; `wal.rs:1867`).
6. `start_oldest_fence → fence_group` (`shards.rs:4416,5210`) → PostgreSQL fence commit → `complete_fenced_group`: insert, committed mirror, publish → `acknowledge_visible:4636` → oneshot receiver → Gate → OTLP response.

**Where independent work waits unnecessarily**

| Serialization point | Exact dependency |
|---|---|
| **Owner awaits retirement** | [`shards.rs:1709`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/shards.rs:1709): `FlushExpired → retire_committed → wal_io.submit(RetireWal).await` at **2745–2751**. The owner cannot dispatch queued requests until this finishes. Deferred controls also stop new dispatch (`4202`). |
| **All manifests share one IO-held mutex** | [`manifest.rs:180`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/manifest.rs:180): `advance` and `advance_safe_segment:204` hold `ADVANCE_GUARD` through read/modify/write, file fsync, rename and directory fsync. Unrelated shard manifests serialize. Staging reaches the same lock through `hot_stage.rs:589–623`. |
| **All retirement frontiers share another IO-held mutex** | [`wal.rs:3115`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/wal.rs:3115): `retire_segments → delete_closed_segments → cover_released` holds `frontiers` through header/manifest reads and `advance_safe_segment`. Merely replacing `ADVANCE_GUARD` cannot remove this serialization. |
| **Recycling can block another shard opening its WAL** | [`wal.rs:3208`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/wal.rs:3208): `retire_segment_file` holds global `free_segments` across rename and directory fsync. `ensure_segment_locked:3291` needs that mutex while holding its shard state. Retirement additionally scans every shard state at `3070`, coupling it to unrelated append/close work. |

The ingress pool is concurrent; encoder contexts are per worker and removed from their mutex before encoding (`preprocess.rs:936`). Admission’s item mutex protects a counter, not durable IO (`admission.rs:155`). WAL append, sync and retirement share a bounded worker pool, but the measured long tail is **inside jobs**, not its measured execution queue. Permit waiting is excluded from that queue metric.

**What the existing data establishes**

I subtracted before histogram buckets from after buckets. Repetition 2:

| Server measurement | 1 shard | 4 shards | 8 shards |
|---|---:|---:|---:|
| Shard-wait p99 | 486 ms | 2,523 ms | **8,171 ms** |
| WAL-job maximum | 807 ms | 2,747 ms | **8,074 ms** |
| WAL-fdatasync maximum | 227 ms | 188 ms | **233 ms** |
| WAL-pool queue-wait maximum | 3.12 ms | 3.04 ms | **3.45 ms** |
| Fence maximum | 39 ms | 59 ms | **20 ms** |

This strongly implicates owner-blocking lifecycle work. **It does not prove which retirement lock or syscall consumed the eight seconds.** Aggregate histograms cannot establish event correlation or lock utilization.

For one shard, [`dispatch_held:4202`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/shards.rs:4202) prevents another group starting while `Writing` includes sync. The second slot overlaps fencing only. Closed-loop clients awaiting ACKs supply no replacement work, so cores idle during durability and retirement waits.

At 4/8 shards, 64 clients average only 16/8 outstanding requests per shard. Immediate idle dispatch and the 1-ms collection deadline produce smaller groups: **29.3 → 5.66 → 3.37 requests**, approximately **5.2×/8.7× more groups per request**. More shards therefore multiply durability work and opportunities for shared retirement contention. IPC decline alone cannot identify a lock.

**Smallest complete fix**

- **`shards.rs`, `retire_committed`/control handling:** retain the short ownership/cohort transition in the owner; hand physical retirement to bounded background work without awaiting it before request dispatch. Retain pending work on saturation, observe completion/errors, and drain it on shutdown. Avoid unbounded detached tasks.
- **`wal.rs`, `cover_released`, `delete_closed_segments`, `retire_segment_file`, `ensure_segment_locked`:** make retirement/frontier ownership shard-directory scoped; avoid scanning unrelated active states. Reserve and publish recyclable entries under short locks, with filesystem IO outside the shared map lock.
- **`manifest.rs`, both advance functions:** serialize read/modify/write **per manifest path**, shared by frontier and staging callers. Keep same-path exclusion through atomic replacement.

Preserve reference/cohort eligibility, monotonic contiguous recovery frontiers, durable manifest-before-delete ordering, durable recycle-before-reuse ordering, retryable cleanup ownership, and fail-closed WAL sync errors. ACK remains **SLICE + COMMIT sync → existing PostgreSQL fence → visible rows → ACK**. No new PostgreSQL wait is needed.

**Comparison with the prior report**

- Agree with its lock audit and conditional qualifications.
- Agree that global-lock saturation is unproven and fsync amortization independently matters.
- Agree that staging/memory release must not be described as waiting for claim publication.
- Differ on fix priority: **decouple physical retirement from owner dispatch first**, alongside removing cross-shard IO-held locks. Lock partitioning alone leaves the direct request dependency.
- Its proposed profiling could distinguish lock attribution, but is unnecessary to establish this structural defect; I added none.

**Confirmation:** subsequent clean 1/4/8-shard runs should eliminate the retirement-shaped multi-second **shard-wait/ACK tails**, including all eight-shard repetitions, without weakening durability or increasing fence transactions per accepted group. Throughput should improve where those stalls dominated; linear shard scaling is not required because smaller groups still pay more syncs. No files were changed or benchmarks run.