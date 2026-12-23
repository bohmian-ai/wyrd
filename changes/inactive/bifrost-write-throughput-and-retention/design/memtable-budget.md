# Memtable budget from the shared memory root

Supplement to write-path-redesign.md for spec revision 7. Decisions settled
with the maintainer on 2026-11-30.

## Problem

After revision 6 (one fence transaction per group), otlp-logs-tenants-c64
measured 0.78× otlp-logs-c64 (sweep with commit 97770457d). The gap is
encode work, not fencing. The 2 GiB fixed memtable budget, split across 100
uniform tenants, forces memory-pressure flushes of about 20 MB per key. Each
small member is staged as a sorted run, read back, merged and encoded a second
time into a 512 MiB object. The tenants case costs 29.8 ms of server CPU per
1k rows against 20.6 for the single key (diagnostic 2 record).

The fixed budget contradicts the shared memory root: "No role holds a fixed
share" (bifrost-design.md, memory root), yet Scribe ingest is held to 2 GiB on
a 91 GiB host while queries, Forge and transport draw on the whole cap.

## Evidence

All runs used `--cases otlp-logs-c64,otlp-logs-tenants-c64`, each VALID.

| Run | logs-c64 rows/s | tenants-c64 rows/s | Ratio |
|---|---|---|---|
| 97770457d baseline | 359211.6 | 278513.2 | 0.78× |
| Uncompressed staging (reverted) | 358403.9 | 194843.5 | 0.54× |
| Two claims per worker (reverted) | 339303.4 | 252821.6 | 0.75× |
| Diagnostic 1: 60 GiB memtable, size seals only (20261130t035017618z) | 312372.1 | 301253.6 | 0.96× |
| Diagnostic 2: output scratch on tmpfs (20261130t040117141z) | 354132.6 | 273836.4 | 0.77× |

- Diagnostic 1 removed pressure flushes (flushes_pressure 0, staged backlog
  0 MiB) and closed most of the gap. It does not prove steady state: the
  memtable backlog grew from 12.7 to 43.8 GiB across the windows. All 100
  tenants reached 512 MiB together, and the 20 GiB frozen-but-unstaged limit
  refused 3,945 writes (`bifrost_scribe_rejections_total{reason=unstaged}`).
- Diagnostic 2 moved the final-object local write off the WAL disk and changed
  nothing: WAL sync latency held, pressure flushes stayed at a median of 336
  per window. Streaming multipart upload would remove that write and so would
  not close the gap; it remains a separate disk-write improvement.

## Decisions

1. **Memtable ceiling.** The default Scribe memtable budget is
   `max(2 GiB, Bifrost cap / 2)`. It is a ceiling, not a reservation: bytes
   are charged to the shared root as they are held. It covers active bytes
   and frozen bytes waiting for staging or upload. Above 7/8 of it, and
   whenever the shared root refuses Scribe growth, the largest keys flush
   first. `WYRD_MAX_FILE_SIZE_IN_MEMORY` overrides the default.
   On the bench host the default is about 45 GiB; a 4 GiB pod keeps 2 GiB.
2. **WAL cap.** `WYRD_MAX_FILE_SIZE_ON_DISK` defaults to 1 × the memtable
   budget, replacing 4 ×. Encoded WAL bytes for a key do not exceed its
   memtable bytes, so a full memtable's WAL fits under the cap; WAL-cap
   flushes then fall mainly on quiet keys pinning old segments, which is
   their purpose. An explicit value still overrides.
3. **Deferred freeze.** A key at its size target, or selected by pressure,
   freezes when staging or upload can take it. Until then it remains writable
   and counted in the memtable ceiling. The separate frozen-but-unstaged
   admission refusal is removed; writes receive retryable pressure only when
   the memtable ceiling is full. Seals therefore spread out as encode capacity
   frees, rather than arriving as one wave.
4. **Proof.** The bifrost-writes L1 cases run a longer clock (180 s warmup,
   3 × 60 s windows, 300 s drain, 180 s teardown) so several flush cycles land
   inside the measured windows. Each window reports flushes by trigger and
   the memtable and staged backlog; the tenants case counts as steady state
   only when every window completes a size or pressure flush and the combined
   backlog does not grow by more than one hot object target across the
   windows. The ≥ 0.9× pass bar is measured in that sweep.

## Alternatives rejected

- No ceiling, root pressure only: largest members, but memtables could hold
  memory queries and verification need until a flush frees it.
- Quarter of the cap: smaller members (about 195 MiB per tenant at 100
  tenants) for query headroom the shared root already arbitrates.
- WAL cap from data-volume capacity: bounds the right resource but adds a
  volume probe and a second derived value; 1 × memtable meets the need.
- Keep the unstaged refusal, or stagger per-key size targets: the first keeps
  latency spikes at every wave; the second shrinks objects below the hot target
  and does not help keys that are truly at target together.
- Larger claim budget, uncompressed staging, tmpfs scratch: measured above,
  none raised the ratio.
