**The avoidable serialization is WAL lifecycle work inside the shard owner’s dispatch barrier.** `FlushExpired` makes the actor await physical retirement before dispatching another group. Retirement then encounters locks shared across shards that remain held during filesystem I/O. There is also a synchronous close path running directly on the actor’s Tokio worker.

The code proves those dependencies. The timing deltas strongly implicate them in the multi-second tails; they do not identify which individual lock accounts for each stall.

1. **Request → durable ACK, and where it stops**

   Paths below are relative to `crates/vala/vala-bifrost-redux/src/scribe/` unless specified.

   The normal path is:

   ```text
   server http/otlp.rs:484 export_logs
     → Gate::dispatch_prepared (gate/mod.rs:941)
     → dispatch_export → dispatch_canonical (:957, :1098)
     → ScribeImpl::ingest_frame (scribe/mod.rs:1955)
     → prepare_and_dispatch → prepare_and_dispatch_under (ingress.rs:592, :695)
     → preprocess → shards.try_send (:775, :815)
     → shard mailbox → scheduler (shards.rs:1333, :1708)
     → dispatch_next → start_group (:4229, :4142)
     → write_and_sync → write_slices → write_and_sync_commits (:5689)
     → sync_group (:6099) → WAL IO pool → WalSegment::sync_data (wal.rs:1867)
     → start_oldest_fence → fence_group → fence_tenant
       → commit_batch_control_fences (shards.rs:4416, :5210, :5282, :5521)
     → complete_fenced_group: insertion/publication (:4488)
     → acknowledge_visible (:4636)
     → durable_rx resolves (ingress.rs:818) → HTTP response
   ```

   The unnecessary dependencies are:

   - **Inline retirement:** [`handle_command:1706`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/shards.rs:1706) handles `FlushExpired` by awaiting `retire_committed`. That function submits and **awaits completion**, sequentially, of each `RetireWal` at [:2735](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/shards.rs:2735). This is not merely queue admission: `ScribeWalIoPool::submit` waits for the worker result at `execution_lanes.rs:2463`. Meanwhile this actor cannot dispatch queued appends.

   - **The barrier amplifies it:** `route_command` defers lifecycle commands until groups settle (`shards.rs:1669`); `dispatch_held` blocks new groups whenever deferred commands exist (:4201); `run` then drains deferred commands inline (:1580). Old, already-durable generations therefore hold up unrelated new requests.

   - **Synchronous flush/close:** flushes and persistence completions reach `submit_ready → submit_at`. After successful persistence submission, [`submit_at:2601`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/shards.rs:2601) directly calls `close_segments_if_unowned`. That takes the shard state lock and performs trim/sync (`wal.rs:3010–3028`) **on the coordination worker**. Persistence submission itself is nonblocking; this follow-on close is not.

   - **Rotation:** `start_group → rotate_before_append_if_needed → rotate_active_generation_after_preflight` awaits `CloseActiveGeneration` before installing the group (`shards.rs:4151`, :4875). Closing the generation is a legitimate ordering barrier. Awaiting retirement of an empty cohort at :4941 adds physical cleanup to it unnecessarily.

2. **Cross-shard serialization**

   | Shared state | Exact blocking mechanism |
   |---|---|
   | Manifest `ADVANCE_GUARD` | [`manifest.rs:159`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/manifest.rs:159): both advance functions hold one process-wide mutex through read/modify/write, file fsync, rename and directory fsync. Independent shard manifests serialize. |
   | WAL `frontiers` | [`wal.rs:3116`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/wal.rs:3116): one mutex spans header reads, manifest reads and `advance_safe_segment`, including its fsyncs. |
   | WAL `free_segments` | [`wal.rs:3213`](/home/thorrester/Documents/GitHub/wyrd/crates/vala/vala-bifrost-redux/src/scribe/wal.rs:3213): recycling holds the shared map lock through rename/directory fsync. New-segment append acquires that lock at :3290 while holding its shard state. |
   | All shard states | Retirement scans and locks every shard at `wal.rs:3069`, one at a time. It can wait behind another shard’s append or close despite retiring unrelated files. |
   | WAL executor | `execution_lanes.rs:2254, :2372`: foreground append/sync and retirement share workers and permits. Jobs waiting on these locks occupy workers. |

   Other shared state is not equivalent: `retirement_refs` and `deferred_deletes` use short bookkeeping locks; stream-wide `next_lsn` is an atomic allocation. Segment file/sync locks are segment-local. Normal `sync_data` permits concurrent appends and skips already-covered syncs.

3. **What the measurements establish**

   I subtracted before/after histogram buckets. For repetition 2:

   | Milliseconds | 1 shard¹ | 4 shards | 8 shards |
   |---|---:|---:|---:|
   | Shard-wait p99 | 486 | 2,523 | 8,171 |
   | WAL worker-job maximum | 807 | 2,747 | 8,074 |
   | WAL executor queue-wait maximum | 3.12 | 3.04 | 3.45 |
   | Group-cycle maximum | 342 | 416 | 489 |
   | WAL-fsync maximum | 227 | 188 | 233 |
   | Fence maximum | 39 | 59 | 20 |

   ¹ `20261125t195909153z`.

   **Inference:** the dominant multi-second delay is outside ordinary dispatched-group work, consistent with inline retirement. Worker-job timing includes lock waits and filesystem work, so these snapshots cannot distinguish them. Queue timing excludes permit acquisition.

   **Why one shard leaves cores idle:** only one group writes/syncs at a time; the younger group overlaps the older fence, not its WAL stage. Closed-loop writers stop producing while ACKs wait. The 20 ms sync within a 43.4 ms cycle, plus lifecycle barriers, limits available CPU work.

   **Why more shards worsen it:** groups shrink from 29.3 to 5.66 to 3.37 requests, increasing sync/fence work per request, while lifecycle work still meets process-wide serialization. The stable median and variable multi-second tail fit intermittent lifecycle stalls. IPC deterioration alone does not prove mutex contention.

4. **Smallest complete corrective change**

   **Separate logical lifecycle transitions from physical retirement, and make filesystem ownership shard-local.**

   - In `shards.rs`, change `retire_committed`, command handling and empty-cohort retirement to transfer cleanup into bounded, retained background work. Return to dispatch after the safe ownership transition; retain retry ownership if submission fails. Explicit retirement waiters and shutdown must still await completion.
   - Move `submit_at`’s blocking close onto the WAL I/O lane. Preserve the affected generation’s close barrier without blocking a Tokio worker.
   - In `wal.rs`, partition retirement/frontier/free-file ownership by shard directory. Stop scanning unrelated shard states. Do filesystem operations outside shared registry locks.
   - In `manifest.rs`, replace `ADVANCE_GUARD` with same-path exclusion shared by **both** advance functions, including callers from `hot_stage.rs`.
   - In `execution_lanes.rs`, keep background retirement bounded and prevent it from consuming all foreground WAL execution capacity. Merely spawning the existing retirement future leaves this interference intact.

   Preserve: SLICE+COMMIT sync before fence; fence and visibility before ACK; ordered group settlement; staged custody for every cohort member before release; reader pins; contiguous durable frontier before deletion; atomic manifest replacement; crash-safe recycling; retryable cleanup ownership. **No new PostgreSQL waits.**

5. **Confirmation and comparison with the prior report**

   Confirmation would be clean, repeated c1/c64 runs at 1/4/8 shards showing the **multi-second shard-wait/ACK tails disappear**, including repetitions spanning retirement, while durability/recovery checks remain intact. Higher throughput is expected; linear shard scaling is not, because smaller groups still reduce sync amortization.

   I read the prior report after reaching the conclusion above:

   - **Agree:** its lock audit, conditional recycling dependency, timing subtraction, intermittent-stall interpretation and rejection of PostgreSQL fences as the tail’s cause.
   - **Agree:** manifest writes are per represented shard, not automatically every configured shard; saturation is unproven.
   - **Agree:** memory retirement precedes physical WAL retirement; claim publication is not a prerequisite for generation staging.
   - **Incomplete fix:** changing shared locks alone leaves the actor awaiting physical cleanup. That dispatch dependency must also be removed.
   - **Additional finding:** `submit_at → close_segments_if_unowned` performs blocking lifecycle I/O directly on the coordination worker.
   - **Disagree with requiring profiling first:** the unnecessary dependencies are already provable from source. Profiling would quantify attribution, but is unnecessary to justify removing them.

   No repository files were edited, and no benchmarks or profiling were run.