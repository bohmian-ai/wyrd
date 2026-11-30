# Bifrost reads L1: load once, query the production layout

Supplement for spec revision 9 (the direct floor and streaming
publication). Agreed with the maintainer on 2026-11-30. Follows the
ClickBench and OpenObserve convention: load the data once through the
normal write path, then run a fixed query set against whatever layout the
system produced, without forcing data into a tier.

## Problem

- The routine reads sweep is INVALID at revision 9. Its fixtures force rows
  into a tier with `/platform/benchmark/scribe/stage`, which now publishes
  frozen keys of at least 128 MiB directly, so the fixture check fails
  ("staging the Staged half moved 799082 of its 5500000 rows", sweep
  `20261130t153403135z`).
- Each of the 12 routine cases starts its own Postgres and server and
  reloads the same fixture, so the sweep spends most of its time loading.
- Forced tiers measure layouts production never holds (everything staged,
  or everything merged by claims) and miss the one it does (direct objects
  plus staged residue, later Forge output).

## The routine reads sweep

`mise run benchmark:l1:bifrost-reads` runs one load and one query suite on
one server.

1. **Load.** One fresh repository Postgres and one standard-shape server
   (16 vCPU, 32 GiB). The harness writes 55M events, 5.5M spans and the
   UI SQL tables through the production ingest paths with production
   settings: no stage or publish benchmark routes, no forced Forge
   compaction. The load is about 1.5 times the pod's memtable budget
   (about 23 GiB of Arrow against about 15.5 GiB), so Scribe's own flushes stage and publish rows. It
   records the load time and runs the existing exact fixture checks, then
   waits at most 300 s until at least a quarter of the Arrow bytes Scribe
   inserted have left the memtables. If they have not, no query runs: an
   all-memtable layout is rejected.
2. **Queries.** The routine queries run one at a time, in declared order,
   against that server:

   | Query | Clients |
   |---|---|
   | `point` | c1, c64 |
   | `full-scan` | c1 |
   | `span-trace` | c64 |
   | `span-shredded` | c1 |
   | `span-long-tail` | c1 |
   | `ui-sql/ui` | c8 |

   Each query first issues one **cold** request, timed and reported apart,
   then runs today's warmup and three measured windows. Queries never write,
   so no query changes another's data; the cold request is the first time
   the server sees that statement.
3. **Layout.** Before and after each query the harness records where the
   table's rows are: memtable rows and bytes, staged members and bytes, and
   published object count and size distribution, from the server readings
   the cases already capture. The layout is reported, never controlled;
   Forge or publication changing it mid-sweep shows as a before/after
   difference.
4. **Teardown** once, after the last query.

## Records and report

The sweep keeps one record and one summary row per query and client count,
so `capacity report` and the summary table are unchanged in shape. Each row
adds the cold-request latency and the layout before and after. A query
that fails a correctness check or a sample floor is INVALID alone; the
other rows stand. A load failure makes every row NOT RUN. `--cases` selects
which queries run after the load.

## Clock

Load has its own allowance (setup today is 240 s per case; the shared load
gets a declared allowance set from a measured load with headroom). Each
query keeps today's warmup, window, drain and persist allowances. Teardown
runs once.

## Targeted cases

The other read shapes, including the memtable and staged cases, the
Variant filters at other tiers, `ui-sql-10x` and `ui-sql-learned`, stay
targeted with their existing per-case lifecycle. For them the `stage`
benchmark route must again stage every frozen key regardless of the direct
floor, so its "publish nothing" contract holds.

## Out of scope

Forced per-tier routine cases, shared snapshots between cases, new Oracle
metric labels, and Forge scheduling changes.
