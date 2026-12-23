# Shard serialization on WAL retirement

## Outcome

With 64 concurrent writers (`otlp-logs-c64`), durable ACK tails stay bounded and
throughput no longer falls as `WYRD_SCRIBE_SHARD_COUNT` rises. Afterwards we can
say whether shard count is a working throughput lever, and how much of the
1-shard ceiling is left once WAL retirement no longer blocks writes.

## Symptom

L1 `bench:l1:bifrost:writes`, case `otlp-logs-c64`, at HEAD `ab96d77fd` (9950X, ext4 on NVMe).

| | 1 shard | 4 shards | 8 shards |
|---|---:|---:|---:|
| rows/s | 236–274k | 170,597 | 182,083 |
| cores busy | ~8 | 6.3 | 5.3 |
| durable ACK p99 | 565 ms | 2,668 ms | 8,200 ms |
| `Scribe.shard_wait` p99 | 486 ms | 2,523 ms | 8,171 ms |
| longest WAL IO job | 807 ms | 2,747 ms | 8,074 ms |
| longest WAL fdatasync | 227 ms | 188 ms | 233 ms |
| longest WAL IO queue wait | 3.1 ms | 3.0 ms | 3.5 ms |
| longest fence | 39 ms | 59 ms | 20 ms |
| requests per group | 29.3 | 5.66 | 3.37 |

Notes on the table:
- Values come from repetition 2, with the before snapshot subtracted from the after snapshot.
- Median ACK stays around 70 ms everywhere. At 8 shards, ACK p99 across the three repetitions is 8.77 s, 8.20 s and 0.47 s, so the tail comes from intermittent stalls, not steady saturation.
- Runs:
  - 1 shard: `20261125t195909153z`
  - 4 shards: `20261125t201111232z`
  - 8 shards: `20261125t201348728z`

## Findings

Three independent read-only diagnoses agree: `reviews/serial-locks.md`,
`reviews/serial-a.md` and `reviews/serial-b.md`.

Paths below are under `crates/vala/vala-bifrost-redux/src/scribe/`.

1. **The shard owner waits for physical WAL retirement before it dispatches writes.**
   - `handle_command` handles `FlushExpired` by awaiting `retire_committed` (`shards.rs:1706`). That function submits and awaits each `RetireWal`, one after another, through the WAL IO lane (`shards.rs:2735–2751`).
   - While deferred lifecycle commands are pending, `dispatch_held` holds back new groups (`shards.rs:4201`).
   - Result: deleting already-durable segments blocks unrelated new requests on that shard. That delay is counted in `Scribe.shard_wait`.
   - Rotation adds the same kind of cost: it awaits retirement of an empty cohort (`shards.rs:4941`) after the generation close it legitimately has to wait for.
2. **Retirement holds process-wide locks across filesystem IO, so shards serialize on each other.**
   - `manifest.rs:159` `ADVANCE_GUARD`: a single static mutex. Both `advance` and `advance_safe_segment` hold it through read, modify, temp-file fsync, rename and directory fsync. Staging reaches the same lock through `hot_stage.rs` `fold_into_manifests`. The code already marks this ceiling with a `ponytail:` comment.
   - `wal.rs:3115` `cover_released`: holds the global `frontiers` mutex across header reads, manifest reads and `advance_safe_segment`.
   - `wal.rs:3208` `retire_segment_file`: holds the global `free_segments` mutex across rename and directory fsync. `ensure_segment_locked` (`wal.rs:3290`) takes the same lock on the append path while holding its own shard's state lock. So a shard opening a new segment waits on another shard's directory fsync.
   - `wal.rs:3069` `delete_closed_segments`: locks every shard's state lock in turn, so it can wait behind unrelated shards' appends and closes.
3. **A blocking close runs on a coordination worker.** After persistence submission, `submit_at` (`shards.rs:2601`) calls `close_segments_if_unowned`, which trims and syncs while holding the shard's state lock, directly on the Tokio worker.
4. **The 1-shard core ceiling is a separate cause, and it is intended.**
   - Only one group writes and syncs at a time. The second slot overlaps only the older group's fence. A group cycle averages 43.4 ms, about 20 ms of it fdatasync.
   - Closed-loop clients send nothing while they wait for ACKs.
   - More shards shrink groups, so each fsync is shared by fewer rows. Shards therefore don't scale linearly even after this fix.

Ruled out:
- PostgreSQL fences: they get faster as shards increase.
- The `shards.rs:13196` advisory lock: test-only.
- WAL IO pool queueing: under 4 ms.
- Ingress pool and admission mutexes: they guard counters, not IO.
- Claim publication: staging doesn't wait on it.

## Implementation steps

1. **Take retirement off the owner's dispatch path** (`shards.rs`).
   - The owner keeps only the short ownership and cohort transition. Physical retirement (`RetireWal`) goes to bounded background work.
   - That work keeps pending items when the channel is full instead of blocking or dropping them. Errors retry. Shutdown and explicit retirement waiters still await completion.
   - Lifecycle commands that only carry retirement no longer hold back `dispatch_held`.
   - Drop the empty-cohort retirement await from rotation.
   - Matches `architecture/bifrost-design.md` §Receipt handoff and cleanup: one bounded background cleaner per process, and "full channels cannot block ingestion".
2. **Move the inline close onto the WAL IO lane.** `submit_at` → `close_segments_if_unowned` runs as a WAL IO operation and keeps that generation's close barrier.
3. **Make retirement state shard-local** (`wal.rs`).
   - Key `frontiers` and `free_segments` by shard directory, with each entry behind its own lock. A global map lock only looks up the entry and is never held across IO.
   - Reserve and publish free-pool entries under short locks, and rename and fsync outside them.
   - `delete_closed_segments` checks only the owning shard's active segment.
4. **Lock manifests per path** (`manifest.rs`). Replace `ADVANCE_GUARD` with one lock per manifest path, shared by `advance` and `advance_safe_segment`, so the staging and frontier callers still exclude each other on the same manifest.
5. **Keep retirement from starving foreground WAL IO** (`execution_lanes.rs`). Background retirement must not occupy every WAL IO worker or permit that appends and syncs need.

Invariants to preserve:
- WAL ordering:
  - SLICE and COMMIT sync before the fence.
  - The fence and visible rows before the ACK.
  - Groups settle in dispatch order.
  - Failed syncs fail closed.
- Retirement safety:
  - Staged custody for every cohort member before its WAL is released.
  - Reader pins are honored.
  - A contiguous, monotonic safe frontier is persisted before any delete.
  - Manifest replacement stays atomic and is excluded per path.
  - A recycled segment's header is durable before it is reused.
  - Interrupted cleanup can always be retried.
- No new PostgreSQL waits on the hot path.

## Strategy

Prove each fix with a hold test, the way the pipelining work was proven. A
hold test keeps the blocking operation open and asserts that the other side
still makes progress. Write each test first: it fails or hangs before its fix
and passes after. Benchmarks run only at milestones.

### Hold tests

Today the WAL IO pool can hold only the next sync: `hold_next_sync_for_test`
(`execution_lanes.rs:2535`), used by
`later_groups_sync_while_earlier_groups_fence_and_ack_independently`
(`shards.rs:12643`). Extend that test-only hold so it can also catch the next
`RetireWal` or `CloseActiveGeneration`. Do not add a second seam.

| Fix | Hold test | Today |
|---|---|---|
| 1. Retirement off the owner's dispatch path | Hold a `RetireWal`, then send a flush and an append on the same shard. The append is ACKed while the retire is still held. | Hangs on the retire |
| 2. Close moved to the WAL IO lane | Hold the close. The shard actor still dispatches groups and applies completions. | Blocks the coordination worker |
| 3. Shard-local frontier and free pool | Hold shard A's retirement mid-IO. Shard B still opens a new segment and retires its own. | B waits on A |
| 4. One lock per manifest path | Hold shard A's manifest advance. Shard B's advance completes. Two advances on the same path still exclude each other. | B waits on A |
| 5. Retirement can't starve foreground IO | Fill the retirement backlog. Appends and syncs still get WAL IO workers. | n/a (new bound) |

These tests use a real WAL in a temp directory. They need Postgres only where
the existing shard tests already do. Each runs in seconds with
`cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=<module>::tests::<name>)'`.

### Sequence

1. Fixes 1, 2 and 5, each hold test first. Together they remove the direct cause of the 8 s tails.
2. **Milestone check:** one clean c64 run at 8 shards. It should show the multi-second `shard_wait` and ACK p99 tail gone. Retirement and lock contention don't appear at c1, so c64 is the case that matters.
3. Fixes 3 and 4, each hold test first.
4. **Final check:** the full clean sweep described under Verification. This is the run that counts for PASS under the hot-path rule.
5. Run the `test:bifrost` lane, including the replay and crash tests, once at the end, plus `mise run fmt && mise run lints`.

That is two benchmark runs in total.

## Verification

- Every hold test in the table above passes. Two further tests:
  - Same-path manifest advances still exclude each other.
  - Shutdown drains pending retirement.
- Existing WAL, replay and retirement crash tests stay green: the `test:bifrost` lane.
- `mise run fmt && mise run lints`.
- Clean `mise run bench:l1:bifrost:writes` with c1 and c64 at 1, 4 and 8 shards (`WYRD_SCRIBE_SHARD_COUNT`). Done when:
  - multi-second `shard_wait` and ACK p99 tails are gone in every repetition;
  - c64 at 1 shard is no worse than `20261125t194251570z` (253k rows/s, p99 ≤742 ms);
  - at 8 shards, throughput is no lower than at 1 shard.
- Compare against the newest `benchmarks/history/` record for the same host.
