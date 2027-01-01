# Benchmark experiments

Wyrd's benchmarks are opt-in experiments. Each one asks a single declared
question of a release `wyrd-server` on a quiet host, then keeps the answer as
an append-only record in [`history/`](#history). They are not part of any test
lane, `gate`, verify lane, or CI job.

```bash
mise run benchmark:l1:verification   # L1: the 7 routine Verification cases, fast clock
mise run benchmark:l1:verification -- --soak  # those and 6 soak cases, full clock
mise run benchmark:l1:gateway        # L1: the 5 routine Gateway cases, fast clock
mise run benchmark:l1:gateway -- --soak  # the same cases on the full clock
mise run benchmark:l1:bifrost-writes # L1: the 8 routine Bifrost write cases
mise run benchmark:l1:bifrost-reads  # L1: the 12 routine Bifrost read cases
mise run benchmark:l1:bifrost-reads -- --list-cases
mise run benchmark:l1:verification -- --cases direct-verify-c64 --profile cpu
mise run test:benchmark:l1           # one L1 smoke case per category
mise run benchmark:gateway:leaderboard -- --smoke  # four AI gateways, unranked
mise run bench:results               # every history record as one HTML page
```

## L1 cases and sweeps

A **case** is one declared workload, fixture and load configuration, such
as `direct-verify-c64` or `otlp-logs-c64`. A **sweep** is one category
command over selected cases. A **phase** is part of a case's lifecycle, and
a **window** is one measured admission interval.

Each category has one command. With no arguments it runs the category's
routine sweep, in declared order:

| Command | Routine sweep |
|---|---|
| `mise run benchmark:l1:verification` | `engine-verify-c1`, `engine-verify-c64`, `direct-verify-assert-r3000`, `direct-verify-assert-python-r3000`, `direct-verify-assert-typescript-r3000`, `queued-verify-assert-d64`, `mixed-verify-assert-r3000` |
| `mise run benchmark:l1:gateway` | `buffered-1kib-capture-metadata.c1`, `buffered-1kib-capture-metadata.c64`, `streamed-1kib-capture-metadata.c64`, `buffered-64kib-capture-metadata.c64`, `buffered-64kib-capture-payload.c64` |
| `mise run benchmark:l1:bifrost-writes` | the twelve `writes-parquet` cases: `otlp-spans`, `otlp-spans-1k`, `otlp-logs`, `otlp-logs-tenants` (the `otlp-logs` records spread over 50 tenants by default, `-- --tenants <n>` to change it, one request per tenant in turn) and `native-write` at `-c1` and `-c64`, plus `otlp-logs-skewed-c64` (every other request as one big tenant, the rest over 1,000 small tenants in turn) and `native-write-tables-c64` (one tenant's native rows over 100 tables in turn); their `-c1` variants are targeted |
| `mise run benchmark:l1:bifrost-reads` | the seven `production` cases, after one shared load: `point-c1`, `point-c64`, `full-scan-c1`, `span-trace-c64`, the Variant filters `span-shredded-c1` and `span-long-tail-c1`, and the UI pages `ui-sql-c8` |

Verification also has **soak** cases, which a sweep adds only under `--soak`:
`direct-verify-c1`, `-c64` and `-r3000`, `direct-verify-python-r3000`,
`direct-verify-typescript-r3000` and `queued-verify-d64`, all on the
canonical Agents.

Every other registered case is **targeted**: it runs only when selected,
through the same lifecycle and report. Targeted cases include the engine
concurrencies `engine-verify-c4`, `-c16` and `-c128`, the Python
and TypeScript closed-loop Verification cases, the intermediate Rust client
counts `direct-verify-c4`, `-c16` and `-c32`, the Agent-only
`direct-verify-model-c1` and `-c64`, the single-Assert rates
`direct-verify-assert[-python|-typescript]-r2000` and `-r4000`, the
queued depths `queued-verify-assert-d32` and `-d128`, the single-client Gateway shapes, every
forced-tier read (the `hot` and `parquet` families, including the memtable
and staged Variant filters), every `ui-sql` page, and the
`ui-sql-10x` and `ui-sql-learned` families. Arguments go after `--`:

- `--list-cases` prints every exact selector with its family and its
  routine, soak or targeted status from the registry file the driver compiles in,
  `crates/wyrd/wyrd-capacity/src/bin/capacity/cases.tsv`, and builds and runs
  nothing.
- `--cases <id>[,<id>...]` runs exactly those cases in the given order. A
  Bifrost id that recurs across families takes its family:
  `parquet/point-c1`, `ui-sql-10x/staged-ui-c8`; `family/id` is always
  accepted. An unknown, ambiguous or repeated selector, like any unknown
  flag, fails before anything is built. Selected `production` cases run together after one load, at
  the position of the first of them.
- `--soak` runs a Gateway or Verification sweep, routine or selected, on the
  full [case clock](#the-case-clock) instead of its default fast one. Without
  `--cases`, a Verification sweep also adds its soak cases. Bifrost always
  runs its full clock and refuses the flag.
- `--profile cpu|heap|both` attaches the profilers to the routine sweep or
  to a selection. The summary marks every reading diagnostic.
- `--release` measures the non-LTO `bench:build:release` binaries instead of
  the default `dist` ones, for a fast local rebuild. The record's
  `build.profile` names the one measured; compare records of one profile. A
  sweep of any profile but `dist` is never published to history.
- `--allow-dirty` records a dirty source (see [Source](#source)); Gateway's
  `--pace <requests/s>` offers every window open loop at that rate and marks
  every reading diagnostic.

Every case's server runs the standard pod shape: 16 vCPUs
(`WYRD_BIFROST_EFFECTIVE_CPU`, which sizes every server runtime and worker
pool) and 32 GiB of process memory (`WYRD_BIFROST_PROCESS_MEMORY_LIMIT_BYTES`,
or host memory when smaller), from which every Bifrost budget derives. It is
the server's configured shape, not OS isolation, so the measured cores used
can briefly exceed it. A full-host run is a capacity ceiling, never the L1
baseline.

The command prepares the release server and the `capacity` driver once,
before any case clock starts. For Verification it also prepares, once each
and only when a selected case uses it, the engine process, the Python SDK
module and the TypeScript one; a Rust-only selection builds no SDK. It then
runs the cases one at a time. Each case is its own `capacity` process under
its own fresh repository PostgreSQL (a named Compose project), with its own
server, WAL and object storage under a case-owned temporary root, and its
own clients, SDK processes and local provider. An engine case runs only the
engine process: no PostgreSQL, Docker, server or SDK. A case prepares its whole
declared fixture and only its own clients, whether it runs alone, in a
subset, or in the routine sweep, so its declaration never depends on what
else was selected.

The `production` reads are the exception: the selected ones share one
`capacity` process, PostgreSQL, server and load. The load writes 55M
events rows and 5.5M spans into one tenant through the native and OTLP
ingest paths, and the default UI journey into a second tenant
(`bench-001`), each checked exact, under production settings, with no forced Forge compaction. The load is sized
about 1.5 times the standard pod's memtable budget (about 23 GiB of
Arrow against about 15.5 GiB), so
Scribe's own pressure flushes stage and publish rows during it. The load
then flushes once through Scribe's production flush path
(`/platform/benchmark/scribe/publish`: every key is frozen and published
directly or staged, then the staged residue is published, as the age flush
would do later), so every run queries the same fully published layout.
The queries then run one at a time; nothing moves a test row. Each query asks one **cold** request before its warmup,
timed by the client on a statement no earlier request asked and kept out of
every window, and reads the **layout** (memtable bytes, staged runs and
bytes, published Parquet object count, total, smallest and largest) before
that request and after each of its windows. Queries never write, so no
query changes another's data. The forced-tier `hot`, `parquet` and
`ui-sql` cases keep their own per-case lifecycle, and their
`/platform/benchmark/scribe/stage` route stages every frozen key whatever
its size, so it publishes nothing.

### The case clock

| Phase | Maximum | Bifrost writes |
|---|---:|---:|
| Setup: PostgreSQL creation, migrations, server and clients, fixture loading and exact fixture checks | 240 s | 240 s |
| Warmup | 30 s | 180 s |
| Measurement: three equal windows | 90 s (3 × 30 s) | 180 s (3 × 60 s) |
| Drain and capture, every inter-window drain and the final one together | 150 s | 300 s |
| Teardown: stop and reap owned processes, remove PostgreSQL, WAL and object storage | 60 s | 180 s |
| Persist and report the case record | 20 s | 20 s |
| **Total** | **590 s** | **1,100 s** |

Bifrost writes cases run the longer clock so several memtable flush cycles
land inside the measured windows; every other category runs 590 s.

Gateway and Verification run a **fast** clock by default, for iterating on a change: a 10 s
warmup and three 10 s windows, every other allowance, resource and fixture
unchanged, 510 s in all. `--soak` runs the full one. Runs on different
clocks never compare, and only the full clock enters history.

The shared `production` reads run one envelope: setup, which holds the one
load, at most 480 s, then each selected query's warmup, measurement, drain
and persistence allowances, and one 60 s teardown. Each query's record is
judged against its own warmup, windows and drains and the shared setup and
teardown, so the seven routine queries run within 480 + 7 × 290 + 60 s
(2,570 s). The 480 s load allowance is not yet verified on the supported
benchmark hosts.

These are maximum allowances, not sleeps, enforced as absolute deadlines;
nothing renews one after a window. Each window stop freezes the completed
work, interval CPU and counters; requests still in flight drain before the
next window opens and count as late evidence, never as window work. Before
teardown the case reads the publication and maintenance work the server
still holds (memtable bytes, staged members and bytes, outstanding claims
and outbox items): a write case measures throughput to durable
acknowledgement, and outstanding publication is reported beside it.

A case is INVALID when a phase misses its deadline, an integrity or
correctness check fails in any window, a sample floor is missed, or
required lifecycle or measurement evidence is missing. Cleanup belongs to
validity: the supervisor confirms that every owned process (identified by
PID and start time), container, volume, network and the storage root is
gone. A failed case is followed by the next once its cleanup is confirmed;
when cleanup cannot be confirmed within the teardown allowance, the sweep
stops and records every later case `NOT RUN`. Among the `production` cases,
a query that fails a check or floor is INVALID on its own row while the
others stand; a failed load, or a query the shared process never reached,
is `NOT RUN`.

The full-size phase timings are not yet verified on the supported
benchmark hosts.

### Aggregates and validity

A case's rates and efficiencies are ratios of the three windows' summed
work, seconds, input bytes and server CPU, never averages of window ratios.
Its percentiles pool the three windows' histogram counts, keeping the sample
count and bucket bounds. Previous performance targets do not apply to
L1 cases, in ordinary or profiled sweeps: a case reports them as
inapplicable. Verification cases have these current goals, each
judged in every window on its own; the first four are strict p99 limits:

| Goal | Cases | Limit |
|---|---|---|
| `invocation-p99`: the SDK call until its result is usable | `direct-verify-assert-*`, `mixed-*` | < 2 ms |
| `arrival-p99`: the call's due slot until its result is usable | `direct-verify-assert-*`, `mixed-*` | < 2 ms |
| `server-http-p99`: the server's whole HTTP request, encoding included | `direct-verify-assert-*`, `mixed-*` | < 500 µs |
| `agent-overhead-p99`: the execution less its model and tool time | canonical `direct-verify-*` | < 500 µs |
| `job-backlog`, `scribe-backlog`: whether the waiting jobs, or Scribe's pending records, kept growing inside the window | `mixed-*` | no established growth |

One window at or over the limit misses the goal. A reading whose bucket
spans the limit leaves it unsettled. A backlog misses at any growth its reads
establish, however small, and is met only when they rule growth out. A trend
that noise could explain, one whose bounds span zero, leaves the rate
unproven. A missed goal leaves the case VALID;
missing evidence makes it INVALID. Correctness and
integrity checks and sample floors still judge every window, in the harness
smoke too, and a failure makes the case INVALID. The full case report keeps
every window's readings. Unavailable and inapplicable readings are never
shown as zero.

### The summary table

A sweep ends with one Markdown table, printed with its coverage, mode,
clock and the saved sweep path, and saved as `summary.md` beside `sweep.json`; a
history entry carries the same file. Paste it verbatim and put interpretation in prose
below it. It has one row per selected case in saved order. Bifrost reads
add a Tier column after Case, and Verification and Gateway show their two
latencies in their own columns:

| Column | Content |
|---|---|
| Case | The exact selector |
| Tier | Bifrost reads only: `memtable`, `staged` or `published`, the storage tier the case forces before it queries, or `as loaded` for a `production` case, whose rows were loaded through production ingest and flushed once, so they are published |
| Status | `VALID`, `VALID (diagnostic)` when profiled or paced, `INVALID: <reason>`, `NOT RUN: <reason>`, or `UNMEASURED: <reason>` for a mixed case without a queue reference |
| Throughput | Verifications/s, engine executions/s, requests/s, acknowledged rows/s, queries/s, or UI pages/s |
| Server CPU per unit | Server process CPU milliseconds (user and system, background work included) per verification, request, query or page, or per 1,000 rows for writes, with three decimals |
| Server overhead p99, Client round trip p99 | Verification only, in place of Headline latency: each as its bucket interval with the pooled sample count. A `queued-` case shows `n/a: queued` and its submission-to-commit p99; an engine case `n/a: no server` and one execution's p99, in µs |
| Added overhead p99, Final frame overhead p99 | Gateway only, in place of Headline latency: the server's time less the call's provider waits, until the answer or a stream's first bytes, and until a stream's last frame, are handed off. A buffered case shows `n/a: buffered` for the second |
| Peak backlog, Longest drain | Gateway only: the most records waiting for the background writer at any one-second sample of the three windows, and the longest any window took, from when it stopped starting calls, to finish those in flight and that backlog; over 60 s is INVALID |
| Headline latency | Bifrost writes durable ACK p99; Bifrost reads server query p99 (p95 for `full-scan-c1`) or UI client page p99; labelled, as its bucket interval with the pooled sample count |
| Cold request | Bifrost reads only: the client milliseconds of the `production` case's one cold request; `n/a: forced tier` otherwise |
| Layout before → after | Bifrost reads only: memtable MiB, staged runs and MiB, published objects, MiB and largest object, before the cold request and after the last window; `?` where a reading is unavailable, such as the largest object before anything is published; `n/a: forced tier` otherwise |
| Input | Bifrost writes only: OTLP input MiB/s and input MiB per server CPU-second; `unavailable` for native writes, whose input bytes are not measured |
| Target | Each current goal as `met`, `missed` or `unsettled`; `none` when the case has none, since previous performance targets do not apply |
| Record | The case record's file beside the sweep record, or `unavailable` |

INVALID, NOT RUN and UNMEASURED rows carry their reasons and no performance
cells. Verification sweeps add the engine's matched scaling,
`Q64 / (16 × Q1)`, and the mixed case's queued stream: its completions per
second, the rate offered, whether that rate's reference is confirmed, and
the direct result p99 beside queued work and alone.
Bifrost writes sweeps add each write path's peak rows/s, and reads sweeps
each lookup's 64-client scaling, `Q64 / (64 × Q1)`, derived from the
selected cases (`point-as-loaded-scaling` for the `production` point
queries). A
derived reading is printed only when the sweep selected both of its cases;
one whose input is not VALID says which, and none ever starts a case.

Every table ends with `Definitions:`, the category's columns and headline
latencies with where each interval starts and stops (for example, a Bifrost
read's server query time runs from the request's arrival at the server's
outermost HTTP middleware until its final result frame is handed to the
response body, so network and client time are excluded). Keep it when
pasting the table.

`capacity report <sweep.json>` renders the same table again from the saved
sweep and case records, without live services or temporary artifacts, and
`capacity report <case-record.json>` renders one case's full report: its
identity, verdict and reasons, phase timings against their allowances,
windows, ownership and cleanup evidence, outstanding work, profile captures
or notes, aggregate, and the engine report of its windows. On the machine
that ran it, the report also lists every window's server timing, scan,
counter and gauge series from the local diagnostics beside the case record;
without them (a history copy elsewhere, or `target/` removed) every
measurement still renders and stays valid. Keeping a case record is timed once it is written,
so that persistence time is saved in its sweep entry and the case report
reads it from the sweep record beside it.

## Gateway leaderboard

The leaderboard sends one synthetic document workload through Wyrd, LiteLLM
Proxy, Maxim Bifrost and Kong AI Gateway, and straight to the simulated
provider as a control. It is separate from L1: its records never enter
[history](#history), and `capacity report` and `capacity compare` refuse them.

```bash
# On this machine, with Docker: the whole workflow, never ranked.
mise run benchmark:gateway:leaderboard -- --smoke

# On Linux: find the common rate with rankings hidden, then measure at it.
mise run benchmark:gateway:leaderboard -- --pilot \
  --gateway-host <ssh> --provider-host <ssh> --zone <zone>
mise run benchmark:gateway:leaderboard -- --official <pilot record.json> \
  --gateway-host <ssh> --provider-host <ssh> --zone <zone> [--reversed]

# The tables again, from one saved record or from both orders.
mise run benchmark:gateway:leaderboard -- --report <record.json>... [--sort memory]
```

Each run saves `record.json`, `documents.json` (every message and answer) and
`tables.md` under `target/benchmarks/leaderboard/<start>/`. It exits 0 when
every path did all its work and 2 otherwise. There is no option to change the
rate or workload, or to run or tune one product.

### What each call does

A call asks one of 20 fixed questions: 8,000 `o200k_base` tokens of system
instructions (500), history (1,500), passages (5,500) and question (500).
Every answer is 300 tokens. The counts cover message content, not a
provider's framing tokens; `benchmarks/leaderboard/check_tokens.py` confirms
them from a saved `documents.json`.

| Mode | The simulated provider |
|---|---|
| Buffered | One JSON response at 1.18 s |
| Streaming | First content at 200 ms, 49 more chunks 20 ms apart, then usage and `[DONE]` |

Calls leave on a fixed schedule over kept-alive connections, whatever the
answers do, and every time runs from the scheduled send.

| Run | Rate | Warmup + measured | Hosts |
|---|---|---|---|
| `--smoke` | 5/s | 2 s + 5 s | One machine |
| `--pilot`, `--official` | 200/s, or 100/s after one capacity retry | 10 s + 30 s | Three, Linux, one zone |

### What each path must prove

A path is deployed once from `benchmarks/leaderboard/<path>/`, with every
secret generated for the run. A wrong key must get a 401 and a working key
without access to the model a 403, both before the provider receives
anything. Then buffered runs and its records are reconciled in full,
streaming runs and is reconciled the same way, and the stack is removed
before the next starts. Streaming never starts after a buffered run that did
not reconcile, so neither mode's backlog reaches the other.

Each call's request id joins four accounts of it: the schedule, the
provider's receipt, the checked answer and the gateway's persisted record. A
gateway must send the provider its own credential and never a caller's key,
and within 60 s of the last scheduled send, timed on the driver until it has
read them back, must hold exactly one record per call with the right caller,
model, outcome, duration and tokens and no message body. Wyrd must also report
no active call and empty outboxes. Every path, the control included, must have
asked the same questions in the same order.

Records are read from where an operator reads them: Wyrd's through an
authorized `bifrost.gateway.calls` query, the others' from PostgreSQL or the
collector's file, never from a counter.

| Gateway | Runs as | Persists calls in |
|---|---|---|
| Wyrd | The shipped `wyrd-server`, without `bench`, beside PostgreSQL and a same-host nginx TCP proxy | Bifrost |
| LiteLLM Proxy | Containers: proxy, PostgreSQL | PostgreSQL |
| Maxim Bifrost | Containers: gateway, PostgreSQL | PostgreSQL |
| Kong AI Gateway | Containers: gateway, Vector | Vector's file |

Every image is pinned by digest. Caching, retries, fallback, sampling and
optional tracing are off. All four write their records asynchronously, so a
crash can lose the newest; the record lists each product's disclosures.

### How the tables rank

The buffered table ranks by mean added time to the complete answer, the
streaming table by mean added time to first content. Added time is the
gateway's mean less the control's mean in the same run. Client p50 and p99
stand beside the control's and are never subtracted.

Records that differ in method version, workload, rate, clock, build,
deployment or hardware get separate boards. Only the approved clock and rates
rank. A gateway with any fault, or whose control has one, is listed
unranked with each reason. Smoke and pilot records never rank, and a pilot's
times are hidden. Two gateways whose means differ by less than 0.25 ms or
three standard errors are `inconclusive` until two passes that visited the
paths in opposite orders agree; run the second with `--reversed` and give
`--report` both records.

Memory is the peak sampled PSS of the whole stack: every 500 ms the collector
sums `/proc/<pid>/smaps_rollup` over the gateway, its workers, databases and
log services, and keeps the highest complete sum. A shorter peak can go
unseen. One unreadable process, or a collector that fails its own check on
that host, withholds the figure. It is unavailable on macOS.

### Linux hosts

The driver runs where the command does and starts agents over `ssh` on the
other two. Each host needs this checkout and its built binaries at the same
path; build once with `mise run bench:build:leaderboard` and copy. The gateway
host has 16 vCPUs and 32 GiB, Docker and `python3`, and its agent needs
root to read other users' `smaps_rollup`. The driver and provider hosts need
at least 8 CPUs each, and a run that uses over 80% of 8 cores on either never
ranks.

A pilot prints its decision, recomputed whenever its record is read:

| Decision | Meaning |
|---|---|
| `freeze` | Every path held the rate: run `--official` with this record |
| `retry` | Only capacity fell short: repeat with `--pilot --after <record>` at half the rate for every path |
| `repair` | A host, driver, provider, control or configuration was at fault: fix it and pilot again |
| `stop` | Half the rate also exceeded capacity |

An official run, and a halved pilot, refuse a product whose version, images
or configuration differ from the pilot's, and a pilot made by another method
version, clock or set of questions.

## Prerequisites

The commands run on macOS arm64, Linux x86_64, and Linux arm64, with the same
command line and the same record schema on all three. Each command needs only
the repository toolchain and Docker for the repository's test Postgres.
Before the experiment clock starts, it builds the release server and the
`capacity` driver with frame pointers into `target/profiling`; nothing compiles
while measuring.

Each experiment starts its own plain-child server on the whole host, using a
`file://` store in a temporary directory and a fresh Postgres. Each L1 case
gets its own Postgres, server and storage. No OS resource limits are applied: only Wyrd
configuration declares server limits.

## Measurement

- **One recorder.** A benchmark server installs `wyrd-benchmark` as its only
  metrics recorder before it registers any metric: request timings,
  counters, gauges and diagnostic histograms all land in the snapshots it
  serves at `/benchmark/snapshot` on the loopback metrics port, and no
  Prometheus recorder or exporter runs. A duration that has both a timing
  and a production histogram is recorded only as the timing. The recorder,
  every benchmark-only timing (such as an Agent check's
  `wyrd_verification_agent_phase_duration_seconds{phase}`), and the heap
  sampler exist only in a `wyrd-server` built with the `bench` feature, which
  `bench:build` uses; a shipped build keeps only operational metrics, installs
  Prometheus, and refuses `WYRD_METRICS_BENCHMARK_SNAPSHOT`. CPU and heap
  profiles and the OS's CPU and memory readings remain separate sources.
- **Latency is server-side.** Each judged request is timed inside the server
  from handler entry until its result is ready, its write is acknowledged, or
  its response is handed off, into bounded HDR histograms (3 significant
  digits) the benchmark server serves as cumulative snapshots on its
  loopback metrics port. A window is the bucket difference of two snapshots;
  its counts must match the work it sent. Each percentile is the
  nearest-rank bucket, and a limit passes or fails only when the whole
  bucket is on one side of it. Client round-trip times are recorded as
  diagnostics and never judged.
- **Overhead is per request.** It is the request's elapsed time minus the
  union of its own provider or Verifier waits, recorded into its own
  histogram per request.
- **Throughput is reported twice.** `(W/T)/P` is work per wall second per
  provisioned vCPU (`work/s/vCPU`, P = the pod's 16 vCPUs, or fewer when the
  host offers fewer).
  `W/C` is work per server CPU-second used (`work/cpu-s`), and `C/W` is CPU
  per operation. The report's server CPU column reads `C s / C/T cores used /
  P vCPU`: cores used is measured, P is what the pod was given. Only work
  completed before the window end counts as W, and later completions are
  reported apart. Each report row stands on its own:
  its rate cell carries every `(W/T)/P`, `W/C`, and `C/W` metric, and its
  latency cell the server and client p50/p95/p99.
- **Bytes have declared sources.** An OTLP write's headline is
  `input_mib_per_s_per_vcpu` and `input_mib_per_cpu_s`: the uncompressed
  OTLP protobuf the clients sent and the server acknowledged, the bytes
  ingest comparisons count. Rows per vCPU and per CPU-second follow. The
  uncompressed Arrow MiB the server stored (`stored_mib_*`) come last: they
  fall whenever the schema stores less per row, so they never measure ingest
  speed. Queries report the mean scanned
  rows and bytes of each query's own executed plan, from the same snapshots.
  Those are physical Parquet facts; a memtable batch is never one. `ui-sql`
  also reports `memtable_rows_per_query` and `memtable_bytes_per_query`: the
  captured memtable rows Scribe live reads examined after batch pruning and
  before any row filter, and the recorded decoded Arrow bytes of the columns
  they read, from the window's `bifrost_scribe_live_rows_examined_total` and
  `bifrost_scribe_live_bytes_examined_total` movement per answered query;
  missing, never zero, without the counter or an answered query. Each OTLP
  path's L1 `compression` is the input bytes of one settled sample per
  published Parquet byte of it, input over stored; its `storage_ratio`, which
  native also reports, is published Parquet bytes over retained Arrow bytes.
  Both exclude WAL, staging, and catalog bytes.
- **Cold request and layout.** A `production` read's `cold_ms` is the
  client's time for its one request before the warmup: from sending it
  until the checked answer returns, network and decoding included. The
  server's benchmark phase labels are a closed set, so the server does not
  time it apart; it lands in no window's server histogram. The layout
  readings, `layout_before.*` before the cold request and `layout_after.*`
  after each window, are the server's gauges and the object store's
  listing: memtable bytes, staged members and bytes, and each published
  Parquet object's size. They are server-wide, over every table and tenant;
  `memtable_rows` is recorded missing, since the server exports no resident
  memtable row gauge.
- The `timing` control records the method, precision, range, series bounds,
  the server's benchmark snapshot setting, and the host's measured timer
  resolution. Operator span export stays disabled.

Run on a quiet machine, with no other build, test, server, or benchmark
running. The run samples the whole host for 10 s before and after. If
processes outside the experiment use more than 10% of the logical CPUs, the
run is discarded.

## What each engine covers

| Level | Shape | Windows | Budget |
|---|---|---|---|
| L1 | One isolated case per process, closed loop or paced | 30 s warmup, then 3 × 30 s per case; Gateway and Verification without `--soak` 10 s, then 3 × 10 s; Bifrost writes 180 s, then 3 × 60 s | 590 s per case, 510 s on the fast clock, 1,100 s for Bifrost writes, in the [case clock](#the-case-clock)'s phase allowances |

L1 is the only level that runs. Saved L2 records of the retired competing
experiments stay readable: see [Records and reports](#records-and-reports).

- **Bifrost.**
  - L1 is three experiments at 1 and 64 clients, each with its own record:
    - `writes-parquet`: 2M-row OTLP spans of about 340 B (`otlp-spans`)
      and about 1 KiB (`otlp-spans-1k`) of wire each, OTLP logs, and
      native writes under the production rotation and
      a 10 s retention, complete at their durable acknowledgement with no
      wait for publication. Each path after the first starts once every
      earlier row has published, outside every window, so no path's server
      CPU pays another path's backlog; native runs last because its backlog
      is the largest. Each window records the files and MiB it published
      and the memtable and staged backlog at its stop, and each OTLP
      window its measured `wire_bytes_per_row`; it is not a
      publication-latency or sustained-throughput measurement. Each write
      window also reports server phase p50/p99 (`phase_<phase>_*_ms`, with
      sample counts) from the `bifrost.scribe.write.*` timings, plus OTLP
      protobuf decode, which is labelled unavailable for native writes.
      Group stages are shared by every append of a group, so phases overlap
      and are never summed.
    - `hot`: the rows a query reads before they are published, in a
      memtable or a staged run. Nothing moves by itself (16,384 MB rotation
      sizes, 24 h retention): before any window the driver places the
      fixture through the `bench` build's platform-admin Scribe control
      (`POST /platform/benchmark/scribe/stage` and `.../publish`). It
      publishes 500k day-2 spans, which must teach the server a span Variant
      layout, then loads the first half of 10M events rows and 1M day-1
      spans and stages it, and loads the second half into memtables. Point
      lookups at 1/64 (p99 below 5 ms at 64 on the memtable half) and a small
      aggregate run against each half, and so do `parquet`'s shredded and
      long-tail span filters, bounded to each half's start times.
    - `parquet`: the same fixtures and a 200,000-row native and logs
      storage sample, settled once as Parquet; point lookups at 1/64, a
      small aggregate and a full scan at 1 (scans report p95), span
      `trace_id` Bloom lookups at 1/64, and shredded and long-tail
      attribute filters at 1. Each settled query must carry its own scan
      facts. After settlement, outside every window, it checks that span
      files shred exactly the keys over the 10% threshold and that a
      span-time window prunes, and reads each write path's storage ratio and each OTLP path's compression.
    - Scaling is reported for reads measured at both 1 and 64.
  - L1 sanity floors are the only absolute throughput limits: the native
    peak must reach at least 200k rows/s, and the OTLP peak at least 30 input
    MiB per server CPU-second.
- **Verification.** L1 `direct-verify` asks one question: how much time
  does the server add to a direct `verify`, apart from the Verifier's own
  work?
  - **The workload.** Every call verifies the canonical Verifier: one
    Assert check and two Agent checks. Each Agent check makes two model
    exchanges with a local provider and one `code.run`.
  - **The steps.** Each SDK runs three steps, nine in all:

    | Step | Clients | Load |
    |---|---|---|
    | `direct-verify-c1` | 1 | closed loop: call, wait for the result, call again |
    | `direct-verify-c64` | 64 | closed loop |
    | `direct-verify-r3000` | 64 | paced: 3,000 verifications/s in all |

    The Python and TypeScript steps carry the same names with `python-` or
    `typescript-` after `direct-verify-`. Rust also has diagnostic
    closed-loop cases `direct-verify-c4`, `-c16` and `-c32`, targeted with
    `--cases`, to read throughput and CPU per verification
    against `server_concurrency` as load rises.
  - **The headline number: overhead.** Overhead is the server's elapsed
    time for one execution, less the union of the Verifier's blocks (model
    calls, tools, sandbox). It is what Wyrd itself adds. The
    `agent-overhead-p99` goal reads `agent_overhead_p99_ms`, which
    subtracts only the union of model and tool intervals; the whole
    execution's time stays beside it as `p99_ms`.
  - **The engine cases.** `engine-verify-c1` and `-c64` ask how fast the
    Verifier engine itself is. One `verification-engine` process runs a
    resolved Verifier with no requirements through the production engine,
    from admission to the built result, on 16 worker threads, over bounded
    in-memory hosts. There is no server, SDK, PostgreSQL or Scribe, and each
    task runs one execution at a time. All tasks share one start and one end,
    and the engine process reads its own CPU over that same interval. A task
    that never got to execute makes the case INVALID. `-c4`, `-c16` and `-c128` are
    targeted. Read `rate` in executions/s, `elapsed_p99_us` and
    `cpu_us_per_execution`. `server CPU` and memory are the engine
    process's; its memory includes 16 bytes kept per execution to prove
    every id distinct. An execution is never compared with a hosted
    verification. A refused, wrong, repeated or unrecorded execution makes
    the case INVALID.
  - **The single-Assert cases.** `direct-verify-assert-r3000` and its
    `-python` and `-typescript` twins send one Assert over a 2 KiB context,
    alternating passing and failing verdicts, at 3,000 verifications/s from
    64 callers. `-r2000` and `-r4000` offer less and more. They carry the
    three latency goals above. Late answers stay in the latency
    percentiles and never count as window throughput.
  - **The queued cases.** `queued-verify-assert-d64` keeps 64 submitted
    executions outstanding and replaces one only when the server commits
    its completion; `-d32` and `-d128` hold other depths, and
    `queued-verify-d64` runs the canonical Agents. Nothing polls an
    execution: the driver waits on the server's one running count. Throughput
    counts completions committed inside the window, and the count must equal
    the accepted submissions once the queue drains, or the window is
    INVALID, as is one with under 1,000 samples behind either p99. Read
    `commit_p99_ms` (admission to commit, on the server's own clock),
    `queue_wait_p99_ms`, `outstanding_depth` (the average depth held,
    executions still unfinished at the window's end included),
    `verifications_after_window` and `driver_headroom`.
  - **The mixed case.** `mixed-verify-assert-r3000` runs the
    `direct-verify-assert-r3000` load and paced queued submissions on one
    server at once, each with at most 64 outstanding. Its direct calls carry
    the three latency goals; compare them with the direct case alone. Each
    stream alone makes the case INVALID with one submission never started in
    the window or a start-lateness p99 over 5 ms. The queued stream has its own readings: `queued_scheduled`,
    `queued_admitted`, `queued_unsent`, `queued_errors`,
    `queued_opening` and `queued_outstanding` at the window's two ends,
    `queued_seconds`, `queued_rate`,
    `queued_after_window`, `queued_lateness_p99_ms`, `commit_p99_ms` and
    `queue_wait_p99_ms`. `job_backlog_growth` and `scribe_backlog_growth`
    are the trends of 19 reads inside the window, as shares of the rate
    offered, with their peaks beside them. A drain that empties a backlog
    afterwards changes neither.
  - **The queue reference.** The mixed case submits at half the rate of a
    saved solo run, `queued-verify-assert-d64`: its completions summed over
    its measured seconds. Each host, build profile, clock and workload has
    its own reference under `target/benchmarks/queue-references/`. Every
    VALID, standard, unprofiled solo run updates it:

    1. The first run sets the rate. It is **provisional**.
    2. The next two runs of the same build set the tolerance, the spread
       between them.
    3. A later run of that build within the tolerance **confirms** the rate.
       A slower one changes nothing.

    Confirmation therefore takes at least four solo runs of one build, and a
    later build never changes the rate: it is measured against the original
    pace. Every mixed record carries both rates, the status and the whole
    reference, every run included, in its `queue_reference` control. A provisional case is left out of
    `capacity compare` and of history. Without a reference, a mixed case is
    `UNMEASURED` and is not started; run the solo case first. To start
    over, delete the reference's file.
  - **The complete readback.** After the last window, every L1 Verification
    case reads back every execution it was acknowledged for, warmup
    included, and checks its Verifier, subject, verdict, input and full
    detail, each requirement's id and kind of check included. The record
    keeps the expected and matched counts, bytes and seconds. One execution
    missing, duplicated or wrong, or a readback that does not fit the
    150 s drain and capture allowance, makes the case INVALID.
    The case then publishes what Scribe still holds, inside the same
    allowance, and keeps the time as `publication_seconds`. A warmup that
    was refused, lost evidence, returned a wrong verdict or disagrees with
    the provider also makes the case INVALID; its times and counts are
    never reported.
  - **How to read a row.** Overhead varies with the load the server
    carries, and a closed loop fixes only the client count. Each step
    records `server_concurrency`, the average number of executions in
    progress (their summed time over the window). A client that spends
    longer in its own SDK between calls keeps fewer executions on the
    server, so compare closed-loop rows within one SDK only. To compare
    SDKs, use the `-r3000` rows: they offer the same arrival rate from
    every SDK. The report opens with a `By language` summary: one table
    per workload, with the three SDKs side by side and a note on whether
    that workload compares them.
  - **The SDK drivers.** Every SDK calls its public `observe().verify`,
    which runs the shared Rust `wyrd-client`.
    - Rust clients are async tasks inside the benchmark controller, which
      also hosts the local provider.
    - Python clients are threads in one child Python process
      (`sdks/wyrd-sdk-python/tests/benchmark_driver.py`).
    - TypeScript clients are Promise loops in one child Node process
      (`sdks/wyrd-sdk-ts/wyrd/tests/profile/verification-driver.mjs`).

    The controller drives a child process over stdin with one line per
    window (`{"run": {"clients", "seconds", "rate"}}`). The child times each
    call with its own clock and answers with every call. Each child starts
    and loads its applications before the first window.
  - **Paced steps.** In a paced step, client `i`'s `k`-th call waits for
    slot `i + k × clients`, due `slot / rate` seconds after the window
    opened. The window opens only once the driver's setup is done, and
    every slot due before it ends is sent, however late. Each call records
    how late it started, measured immediately before `verify`. A slot never
    sent is missed. A start-lateness p99 over 5 ms is late. Either makes the
    repetition INVALID, so a client that cannot keep up never passes as a
    lighter load. `arrivals_late` counts the calls that started more than
    5 ms late, and `arrivals_late_first_ms` and `arrivals_late_last_ms` give
    when the first and last of them were due. Late calls bunched at the
    start point at the window's setup; spread across it, at a recurring
    pause. `arrivals_wake_p99_us` is how late callers woke, before
    preparing their calls. `scheduled_ready_p99_ms` runs from the due slot
    until the result is usable, so a late start counts against it. The Python driver also reports its
    interpreter's garbage collections (`driver_gc_collections`,
    `driver_gc_max_ms`), and `arrivals_late_in_gc` counts the late calls
    whose wait overlapped one.
  - **Readings beside overhead.** None of these judge or invalidate.
    - `client_p*_ms`: end-to-end latency from just before the public
      `verify` until the decoded result returns. `client_ready_p*_ms` runs
      until every outcome, citation and data value is materialized, and
      `client_materialize_p*_ms` is the difference. Outside the
      single-Assert cases client latency has no goal, but a missing or inverted sample makes the repetition
      INVALID.
    - `phase_<phase>_p99_ms` and `_max_ms`: where the overhead goes. The
      phases are `admit`, `load`, `prepare`, `engine` and `stage`.
      `outside` is the time in no phase, split into `outside_before` (before
      the first phase), `outside_between` (between phases) and
      `outside_after` (after the last phase).
    - `overhead_over_500us`, `_1ms`, `_5ms`, `_10ms`: how many executions
      exceeded each bound.
    - `diagnostic.server.{workspace,tool,sandbox,capacity,runnable,model}`:
      where the engine's time goes, as per-execution unions of workspace
      setup, tool calls, sandbox operations, waits for sandbox memory,
      waits for a runnable Python turn, and model calls. They are nested
      inside the engine and overlap across concurrent Agents, so never add
      or subtract them. The capacity and runnable waits sit inside the
      Verifier's blocks, so they are never counted as overhead.
    - `diagnostic.<python|typescript|driver>.*`: the client's own
      timings. These cover the shared client's `client.verify`,
      `client.http` and `client.http.attempt`, and the binding's
      `sdk.verify` (input conversion, shared core, output conversion, and
      for TypeScript the dispatch until the native future first runs).
      Python also splits that core as `sdk.verify.native`: `trace` (reading
      the caller's span), `run` (the shared client with the GIL released)
      and `attach` (waiting to hold the GIL again).
      They need the `bench` native modules: run `mise run
      bench:build:sdks`, then `py:setup` and `ts:build` again afterwards. A
      driver without them reports no window and leaves attribution
      unfinished.
    - `client_cpu_seconds` and `client_peak_memory_bytes` belong to the
      client process. For Rust, that process also holds the controller
      and the provider.
  - **Driver budget.** The driver may use at most 80% of its 8-core
    budget. For a Python or TypeScript step that budget covers the
    controller's CPU plus the child's, since both generate load.
- **Gateway.**
  - L1 `overhead` runs buffered, streamed, and 64 KiB capture calls at
    1 and 64 clients. It has no latency target. Every window of every case
    needs 1,000 server timings behind its added overhead p99, and a stream
    another 1,000 behind its final frame's, or the case is INVALID.
  - Each call carries its own marker in its request and its answer, whose
    sizes never change. The client checks the exact content it got and, for
    a stream, the order of its events. After the last drain the driver
    reads back what Wyrd recorded, in bounded batches by request id, outside measured time: one record per answered call,
    holding exactly that call's request and answer under payload capture
    and neither under metadata capture. A missing, extra or swapped body
    makes the case INVALID. The case record keeps the expected and matched
    counts, warmup apart from measured calls, the bytes read and the time
    taken, all within the case's one drain and capture allowance.

Flags:

| Flag | Applies to | Effect |
|---|---|---|
| `--profile` | every command | Adds optional samply CPU captures and per-step server heap profiles under `target/benchmarks/` (see [Profiling](#profiling)). |
| `--allow-dirty` | every command | Records a dirty source (see [Source](#source)). |
| `--list-cases`, `--cases a,b` | `benchmark:l1:*` | Lists the category's selectors, or runs exactly the selected cases in order (see [L1 cases and sweeps](#l1-cases-and-sweeps)). |
| `--soak` | `benchmark:l1:gateway`, `benchmark:l1:verification` | Runs the full case clock instead of the fast one, and adds Verification's soak cases (see [The case clock](#the-case-clock)). |
| `--pace <requests/s>` | `benchmark:l1:gateway` | Offers every window open loop at that rate, at most one open call per step client, and one missed or capped arrival, or a start-lateness p99 over 5 ms, makes the case INVALID. Lateness runs from the scheduled arrival to the start of its request. It is a matched-load diagnostic: the record names the rate in its `workload` control, keeps each window's missed and capped counts and its lateness histogram, adds post-drain resident and governed memory by owner to each repetition's observations, and stays under `target/benchmarks/`. |

The Bifrost experiments' server inherits `WYRD_SCRIBE_SHARD_COUNT` from the
command's environment (default 1 shard). A set value is named in the record's
`limits` control, so a comparison shows which shard count each ran at. For
example,
`WYRD_SCRIBE_SHARD_COUNT=4 mise run benchmark:l1:bifrost-writes -- --cases native-write-c64`.

## Verdicts

Benchmarks are measurements, not CI: a slower result is evidence, never a
failure. Every run ends with one verdict and exit code:

- **VALID (0):** the measurement is trustworthy and complete, and every
  correctness and integrity criterion holds in every repetition.
- **INVALID (2):** the evidence cannot answer the question, so the run does
  not count. Causes include:
  - a correctness or integrity criterion (errors, wrong answers, lost or
    duplicated rows, an undrained queue) failing in any repetition;
  - a busy host, or a driver above 80% of its 8-core budget;
  - an open-loop miss, or send lateness p99 above 5 ms;
  - too few samples: under 1,000 per repetition behind a p99, or 200 behind
    a p95;
  - a server timing observation that is missing, extra, duplicated, or
    malformed;
  - a missing or reset CPU reading;
  - an overrun budget, an interruption, or a failed workload;
  - a dirty source without `--allow-dirty`.

Nothing exits 1. A performance target (an SLO, a sanity floor, a backlog or
byte bound) of an earlier experiment record judged its median repetition; an
L1 goal judges every window (see
[Aggregates and validity](#aggregates-and-validity)).
A target is reported as
`met`, `missed`, or `unsettled` when a reading's precision cannot decide it;
a target never changes the verdict or the exit code. Strict targets (`<`)
are missed on equality. An L1 sweep continues after an INVALID case whose
cleanup was confirmed, keeps each case record, and exits 0 only when every
selected case is VALID, else 2.

## Records and reports

An L1 sweep keeps one case record per attempted case and one sweep record
beside them, both carrying the L1 case protocol and its version:

```text
target/benchmarks/l1/<category>/<sweep start>/sweep.json
target/benchmarks/l1/<category>/<sweep start>/NN-<family>-<case>.json
```

A case record embeds the engine record of exactly that case with its
lifecycle, and is compact. The `production` reads share one case process,
artifacts directory `NN-production/` and engine record; the supervisor keeps
one case record per query from it, holding only that query's step,
criteria and reasons and a lifecycle charged with that query's windows and
drains beside the shared setup and teardown, with its own verdict. Its
windows carry `cold_ms` and the layout readings. A case record is otherwise
compact: provenance, configuration, every window's
readings, the aggregate, sample counts, bucket bounds, status and reasons.
Neither record holds the window histograms the aggregate was pooled from or
the raw timing snapshots. Those snapshots are local diagnostics, kept
gzipped under the case's directory,
`NN-<family>-<case>/timings/<step>/repetition-N.json.gz`, beside its
server log and any profiles; they never enter history. A case record
compares only with another, so new-protocol evidence never enters a reader
that assumes the earlier protocol. Earlier schema-3 L1 records keep their original interpretation.

Earlier L1 and L2 experiments each appended one JSON record, schema version
3, which `capacity report`, `capacity compare` and `bench:results` still read
with its own level, timing and verdict; a reader refuses any other version.
A clean, unprofiled full run of the whole plan, VALID or INVALID, entered
history:

```text
benchmarks/history/<engine>/<experiment>/YYYYMMDDTHHMMSSZ-<sha9>.json
```

A record holds:

- the command and non-secret configuration;
- the host, build, and source;
- the declared controls and criteria;
- every repetition's metrics, units, sample counts, server and driver CPU,
  and the server's opening and peak resident memory;
- every criterion's outcome, every reason, and the verdict.

Its report is regenerated from the record alone:

```bash
target/profiling/release/capacity report benchmarks/history/bifrost/parquet/<record>.json
```

Given several L1 records, `capacity report` reads the highest single-Assert
rate all three SDKs share:

```bash
target/profiling/dist/capacity report <sweep-or-case.json> <sweep-or-case.json>...
```

It reads the unprofiled full-clock `direct-verify-assert-*` records of one
host, build, commit and vCPU count, the first record's, and lists any other
as not read. Run each rate with
`mise run benchmark:l1:verification -- --soak --cases <ids>`. An SDK confirms
a rate with at least two independent runs that met every goal and none that
missed one. The reading names the highest rate confirmed on all three, every
tested rate above it that is not confirmed and why, and the next tested
failure with each SDK's first missed goal and what the run shows limited it:
the server when its own request time missed, that SDK when only the call did,
and neither when only the arrival goal did, since the wait came before the
call. The server's ceiling is unknown when nothing failed, when a driver
saturated at or below the failing rate, or when no miss there was the
server's. It never starts a run.

A step's detail ends with its `diagnostics`: readings stored in each
repetition as `diagnostic.<observation>.<stat>` (`count`, and `p50_us`,
`p95_us`, `p99_us`, `mean_us`), judged by no criterion. Each observation is
listed with its declared boundary and population, then one line per
repetition with its count, nearest-rank bucket bounds, and mean bounds, so a
slow repetition is never hidden behind a median. All are wall time, not CPU
time; observations overlap (Gateway `queue_delay` includes `phase.admit`, and
`server_elapsed` contains every request phase), so their values are never
added, and percentiles are never subtracted. An inapplicable observation,
such as Gateway `phase.relay` for a buffered call, says so; a missing
required one makes the repetition INVALID; a record that predates
diagnostics says they are unavailable. Gateway L1 records each phase of
`wyrd_gateway_phase_duration_seconds`, `queue_delay`, the answer handoff's
`server_elapsed`, `provider_excluded`, and `residual`, and the Scribe
`outbox_write.scribe` batch writes, each over its own window population.

After the diagnostics, `capacity report` lists each measured repetition's
server window: every timing series by boundary, outcome, case, and phase;
every scan series; and every counter that moved, gauge, and histogram with an
observation, read from the window's two snapshots the run keeps under
`timings/<step>/repetition-N.json.gz` in its raw evidence directory
(`.json` in runs before they were compressed). These are local diagnostics:
without them the report omits only this listing. Counts,
nearest-rank bucket bounds, and mean bounds are of that window alone.
Oracle's `oracle_query_profile_*_total{event}` counters break a query's time
into planning and operator stages, such as `Oracle.physical_planning`,
`LiveScribeExec.fragment_open_time`, and `DataSourceExec.time_elapsed_opening`.

When reporting a run, paste this report, fresh or regenerated with
`capacity report <record>`, and append interpretation below it. Do not
replace it with hand-built tables or extract results from raw snapshots.

To compare two VALID runs of one experiment, such as a change against its
baseline:

```bash
target/profiling/release/capacity compare <before.json> <after.json>
```

Each step both runs measured gets one table, with a row for every metric
(diagnostics aside): `before` and `after` are each run's median with its
repetition range as `[min–max]`, `change` is the change of the medians, and
`outside spread` says `outside: higher` or `outside: lower` when the two
ranges do not overlap, adding `better` or `worse` for a metric that declares
a direction, and `no measured change` when they overlap. A histogram median
shows its bucket; its change compares the bucket upper bounds and it has no
spread verdict. Runs of different experiments, or an INVALID run, are
refused with exit 2.

Two L1 sweeps, two case records, or one of each compare the same way, one
case at a time: each case both measured gets its table, and the cases only
one measured are named. There `before` and `after` are the case's own
values, a ratio of its windows' sums or a percentile of their pooled
histograms, with the windows' range beside them. Two runs of a case compare
only when they were measured the same way. A different host, clock, workload,
fixture, offered load, build profile or flags, vCPU count, profiler or
diagnostic mode is refused by name, as is a case that is not VALID. Without
an earlier comparable record, report the absolute values alone.

## History

History is the `benchmark-records` branch, which shares no commits with the
code. A checkout that runs benchmarks mounts it as a worktree at
`benchmarks/history/`, which code branches ignore:

```bash
git worktree add benchmarks/history benchmark-records
```

Git checks a branch out in one worktree at a time; to use history from
another checkout, move it there with `git worktree move`. The recorder writes
history and `bench:results` reads it only there.

A clean, standard, routine L1 sweep on the full clock (no `--cases`,
`--profile` or `--pace`, and Gateway and Verification with `--soak`) whose every case is VALID and was measured from one clean commit
is published at its end to `l1/<category>/<sweep>-<sha9>/`: its
`sweep.json` and case records, never their artifact directories or
diagnostics. Each file must fit the pre-commit 1 MiB limit; a file over it,
or an existing destination, leaves history unchanged and the sweep exits 2
with its records under `target/`. The sweep prints `history: <directory>`,
or `history: not published: <reason>`. `capacity report` renders the
published copy.

Verification has two more conditions. Every case must have run on the
designated Linux host: the one whose record fingerprint the committed file
`benchmarks/verification-host` holds in the measured commit; a copy in the
working tree counts for nothing. Until a maintainer commits that file, no
Verification sweep enters history. The mixed case's record must also prove its
queued rate: its reference is for the same host, build profile, clock and
workload, its runs are clean and confirm it again when replayed, and the rate
offered is half the source's.

To keep a run's records, commit them inside `benchmarks/history/` (on the
`benchmark-records` branch) and push that branch. Never commit records on a
code branch.

`mise run bench:results` writes every record in history into one self-contained
page, `target/benchmarks/results.html`, read from the records alone. For
each experiment it shows the question, the method (host, build, timing,
validity rules, workload), every step's results with each repetition, the
criteria outcomes and why the verdict is what it is. Its history charts any metric of
any step across runs in chronological order against its limit, and ticking
runs compares them side by side. A file that does not read as a current
record is shown as stored and marked.

## Source

A record names the measured commit. A dirty tracked tree refuses the run as
INVALID. `--allow-dirty` measures it anyway and records the SHA-256 of
`git diff HEAD`.

## Profiling

`--profile [cpu|heap|both]` selects the captures; bare `--profile` is
`both`. A CPU capture runs `samply record` against each server process with the same
invocation on every platform, and saves the captures under the run's
`target/benchmarks/` artifacts. A profile is diagnostic only. When samply is
missing or a capture fails, the record carries a note instead, and the
verdict is unchanged.

Run a profiled experiment with its normal task, narrowed to the cases in
question:

```bash
mise run benchmark:l1:gateway -- --cases buffered-64kib-capture-metadata.c64 --profile cpu
```

The captures land in the case's `profiles/` directory,
`target/benchmarks/l1/<category>/<sweep start>/NN-<family>-<case>/profiles/`,
and the case report lists each one. Read a CPU capture with the harness:

```bash
target/profiling/release/capacity profile profiles/<step>/cpu-server-<pid>.json.gz              # every thread group
target/profiling/release/capacity profile profiles/<step>/cpu-server-<pid>.json.gz wyrd-scribe  # threads whose name contains it
```

For each thread group it prints the samples (about 1 ms of CPU each), then
the top functions by self and by inclusive samples. Thread names are cut to
15 characters (`wyrd-scribe-ing`, `tokio-rt-worker`), so filter by a prefix. `samply load` opens the
same capture as a flame graph.

A heap capture (`heap` or `both`) profiles the server. Once the fixtures are
loaded, the run asks the `bench` server build to start sampling its heap:
about one allocation per 512 KiB allocated, recorded with its call stack,
through the same mimalloc allocator the server always uses. After each
measured step, the run saves `profiles/heap-<role>-<step>.pb.gz` for the
server and the driver, a symbolized pprof
profile with Go's four heap sample types: `alloc_space` and `alloc_objects`
count everything the steps so far allocated, freed or not, and `inuse_space`
and `inuse_objects` what they still hold. Memory allocated before sampling
started is in neither.

Resident memory can grow far past `inuse_space`: memory a step allocates and
frees before it ends is gone from `inuse_space`, but the allocator may keep
its pages. `alloc_space` shows which code allocated it.

```bash
pprof -top profiles/heap-server-<step>.pb.gz                                      # what is held after <step>
pprof -top -base profiles/heap-server-<earlier>.pb.gz profiles/heap-server-<step>.pb.gz  # what <step> still holds beyond <earlier>
pprof -top -sample_index=alloc_space -base profiles/heap-server-<earlier>.pb.gz profiles/heap-server-<step>.pb.gz  # what <step> allocated
```

`pprof` is Google's profile viewer, installed locally (`go install github.com/google/pprof@latest`);
`-http=:8080` opens a flame graph. Each stack starts at the code that asked
for memory, with the allocator and the standard library's `Vec` and `Box`
plumbing trimmed. Inlined frames carry short names in the bench build's
line-table debug info; `-lines` shows their files and lines.

### Python and TypeScript clients

A profiled Verification L1 case starts the driver of the SDK it uses, and no
other, before its first step, so its captures include that driver under the
`python` or `typescript` role. A Rust case captures the server and the
driver, and an engine case its `engine` process and the driver. A capture
that fails is noted beside the others and never changes the case's validity.
The sweep builds the diagnostic native modules its cases need
(`bench:build:sdks:python`, `bench:build:sdks:typescript`): a `bench` Python extension and napi addon,
which record the shared client's timings and the binding's `sdk.verify`
boundary and sample their own native allocations. They are never published;
run `mise run py:setup` and `mise run ts:build` again afterwards.

CPU: the same samply capture as the server's
(`profiles/<step>/cpu-<language>-<pid>.json.gz`). A CPU-profiled driver starts
with its runtime's perf map, Python's `-X perf` and Node's
`--perf-basic-prof`, from which samply names Python and JavaScript frames
beside the native module's. Node then also writes a V8 log, kept as
`v8-typescript.log` beside the server log, never in the package directory.
A frame shows CPU only; waits come from the recorded phases.

Heap, saved after each step as `profiles/heap-<language>-<step>.*`:

| File | Python | TypeScript |
|---|---|---|
| Managed | `.tracemalloc`: every managed allocation still held, traced since the driver started | `.heapprofile`: V8's sampling heap profile since the driver started, collected objects included, so allocation volume; `.heapsnapshot`: what is still live |
| Native | `.pb.gz`: the extension's sampled allocations, allocated and still live | `.pb.gz`: the addon's sampled allocations, allocated and still live |

A driver whose native module is not a `bench` build saves no native file;
the record notes it and marks the profile incomplete. `tracemalloc` records
what the managed heap still holds and its peak, not the volume a window
allocated and freed.

```bash
python -c 'import tracemalloc; [print(s) for s in tracemalloc.Snapshot.load("profiles/heap-python-<step>.tracemalloc").statistics("lineno")[:20]]'
pprof -top -sample_index=alloc_space profiles/heap-python-<step>.pb.gz
```

Open a `.heapprofile` or `.heapsnapshot` in Chrome DevTools (Memory panel).

Every repetition also records `opening_memory_bytes`, the server's resident
memory as its window opened, beside `peak_memory_bytes`. Peak minus opening
is the memory that window added, in profiled and unprofiled runs alike.

Server CPU and memory are the server process's own. Its Python worker
children are recorded apart, in every verification step, as
`worker_cpu_seconds` and `worker_peak_memory_bytes`. Worker CPU is the growth,
over the measured window, of the CPU of the children the server has reaped
(the `bench` snapshot's `wyrd_process_reaped_children_cpu_seconds`, from
`getrusage(RUSAGE_CHILDREN)`) plus the growth of its live children's CPU. A
worker that starts or exits inside the window therefore counts only its CPU
inside it. Worker memory is the sampled peak of the live children's summed
resident memory; new children are found every 100 ms. Either reading is
missing, never zero, when a counter was unavailable or no worker was
sampled. Records written before these readings existed keep server CPU as
the parent's alone. `worker_spawns`, `worker_resets` and `worker_reaps` count the
workers started, reset for reuse and reaped inside the window, from the
server's `wyrd_verification_python_worker_events_total` at the window's open
and stop scrapes.
