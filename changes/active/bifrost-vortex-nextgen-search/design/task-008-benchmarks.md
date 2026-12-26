# TASK-008 — Vortex storage and component benchmarks

[TASK-008](../tasks/TASK-008-vortex-storage.md#benchmark-amendment) · [Plan](../plan.md) · [Benchmark rules](../../../../benchmarks/AGENTS.md) · [ClickBench](../../../../benchmarks/clickbench/README.md)

**Approved amendment.** The [benchmark hold](../plan.md#benchmark-hold) remains active.
Run no mini benchmarks, full benchmarks or profiles during the hold.
Timing requires separate authorization after release. The runner is planned
and the 60-second target remains unverified.

Measure the cost of writing, opening and searching real Vortex files. Establish whether the new edition preserves unindexed performance, whether selective searches avoid unnecessary work, and where indexed evaluation becomes more expensive than exact evaluation.

## 1. Scope

Use one two-stage benchmark runner. Separate production storage measurements from detached component measurements. Label them explicitly in every report.

| Capability | Benchmark scope | Owner |
|---|---|---|
| Current-edition unindexed Vortex writes and reads | Real files | TASK-008 |
| Indexed OTLP log bodies | Real files | TASK-008 |
| Indexed custom UTF-8 fields | Real files | TASK-008 |
| Selective, phrase, absent and dense text searches | Real files using the storage reader and common matcher | TASK-008 |
| Trace IDs, incoming links and conversation IDs | Detached encoded ranges | TASK-006 |
| Shared histories, repeated prompts, restricted occurrences and sensitive fields | Detached encoded ranges | TASK-005/006 |
| Parameterized SQL, distributed execution and scoring | Deferred | TASK-009 |
| Managed span publication and lookup | Deferred | [TASK-011](../tasks/TASK-011-agent-telemetry.md) |
| Ranked agent discovery | Deferred | TASK-012 |
| ClickBench qualification, SearchBench and integrated search costs | Deferred | TASK-013 |
| Exgentic and comparative agent workloads | Deferred | TASK-014 |

TASK-008 registers readers for all three layouts. It activates production indexing for logs and custom text only.

Do not activate specialized span publication to make a benchmark possible.

### Prerequisites

- Complete [integration prerequisite G](../plan.md#phase-2--integration-prerequisite-g).
- Pin the existing writer and edition before cutover.
- Preserve the first equally indexed log revision after TASK-008/009 predicate parity and before TASK-011 generalization.
- Obtain separate benchmark authorization after the hold ends.

Functional acceptance, corruption tests, resource accounting and real server journeys remain mandatory independently of this benchmark.

## 2. Runner

Add one opt-in mise task.

```bash
# Stage 1 — deterministic input
mise run benchmark:bifrost:vortex -- \
  --keep-state /tmp/vortex-state

# Stage 1 — supplied input
mise run benchmark:bifrost:vortex -- \
  --file /data/logs.parquet \
  --keep-state /tmp/vortex-state

# Stage 2 — read and search
mise run benchmark:bifrost:vortex -- \
  --reuse-state /tmp/vortex-state

# Focused diagnostics
mise run benchmark:bifrost:vortex -- \
  --reuse-state /tmp/vortex-state \
  --cases text.rare \
  --profile cpu
```

These commands describe the planned mise task.

### Flags

| Flag | Behavior |
|---|---|
| `--file <path>` | Stage 1 only. Accept Parquet, Arrow IPC or JSONL. |
| `--text-column <name>` | Select the input text column. Default `body`. |
| `--keep-state <dir>` | Run Stage 1 and preserve completed fixtures. |
| `--reuse-state <dir>` | Run Stage 2 against immutable completed fixtures. |
| `--list-cases` | Print case IDs, variants, fixture requirements and measurement boundaries. |
| `--cases <ids>` | Select cases without changing their declared measurement plans. |
| `--profile cpu\|heap\|both` | Run diagnostic captures. |
| `--allow-dirty` | Permit local diagnostic work and record the dirty state. |

Require exactly one state flag except when listing cases. Reject incompatible flags, incomplete state and unsupported input.

Use a quiet host and the same build settings as ClickBench. Record actual resources and configuration.

### Implementation ownership

- `wyrd-capacity` owns command parsing, orchestration, measurement plans, records, comparison and reporting.
- A separately built benchmark worker exercises Redux through its existing `bench_support` module.
- The worker uses `BifrostVortexWriter`, production readers and the existing TASK-001/005/006 implementations.
- `wyrd-benchmark` owns benchmark measurements and heap sampling.

Keep `wyrd-capacity` independent of Redux and `wyrd-server`. The existing `bench:build` deliberately preserves that boundary.

Build the worker separately through mise using matching dist settings. Enable Redux `bench-support` and `wyrd-benchmark/bench` only in the benchmark build. Keep `test-support` out of measured binaries.

No `cargo bench`, Criterion runner, standalone benchmark script, additional metrics recorder or production instrumentation.

## 3. Fixtures

### File sizes

Use two deterministic fixture sizes.

| Fixture | Rows | Purpose |
|---|---:|---|
| Small | 10,000 | Fixed costs, framing and small-file overhead |
| Large | 1,000,000 | Scaling, selective access and dense traversal |

Use these starting sizes for calibration. Freeze them after the first authorized calibration.

Generate the small fixture as a prefix of the large fixture before applying production ordering. Use a fixed seed, row distribution, schema and ordering.

For supplied input, consume the first contiguous million rows. Reject insufficient input instead of repeating rows or silently reducing the fixture. Record actual input bytes, cardinality, null frequency and text-length distribution.

### Text fixtures

Build each size in four forms.

| Form | Indexed fields |
|---|---|
| OTLP control | None |
| OTLP indexed | String body |
| Custom control | None |
| Custom indexed | One of two UTF-8 fields |

Use the same logical values and final row ordering for each indexed/control pair. Preserve nulls, duplicate values, tokenless strings and nonmatching rows.

Label each predicate independently.

- A selective term.
- A selective phrase requiring positions.
- An absent term.
- Increasingly dense terms.
- A known match in the unindexed custom field.

The generator controls these distributions. For supplied data, derive suitable predicates during preparation and record their actual selectivity. Mark unavailable distributions explicitly. Never modify supplied text to manufacture a result.

### Detached fixtures

Prepare the existing TASK-006 identity and history scenarios independently of production table policy.

Persist their encoded ranges, canonical controls, supplied visibility, field selections and expected answers. Drop builders before reopening.

Include small and large directory populations with fixed matching content to expose work that scales with unrelated data.

## 4. Stage 1 — Write and preserve state

Stage 1 has no one-minute limit.

### Measurement boundary

Start with prepared, ordered Arrow batches. Measure the complete production writer operation through finalization and completion of the local output object.

Include the following work.

- Encoding and compression.
- Index construction and finalization.
- Metadata and footer construction.
- Output writes and writer completion.
- Required allocation, reservation and cleanup work.

Exclude source parsing, fixture generation, sorting performed before the shared writer boundary, correctness verification and preparation of cache-control copies.

Report local writer completion separately from durable publication. TASK-013 owns end-to-end publication measurements.

### Procedure

1. Prepare canonical input and independent expected answers.
2. Warm the writer once using disposable output.
3. Run five measured repetitions per file form and size, alternating indexed/control order.
4. Write each repetition to a fresh destination.
5. Verify emitted edition, coverage and independent canonical recovery.
6. Preserve one verified output per fixture and discard disposable repetitions.
7. Prepare detached fixtures and any cache-control copies.
8. Publish the completed state manifest atomically.

Report individual repetitions and median. A five-write population cannot establish a meaningful p99.

### Write metrics

| Metric | Definition |
|---|---|
| Wall time | Start of writer operation through completion |
| Rows/s | Rows divided by elapsed seconds |
| MiB/s | Canonical input bytes divided by elapsed seconds and 2²⁰ |
| Output bytes | Complete finalized object length |
| Index bytes | Actual optional index ranges, including their directories and metadata |
| Index overhead | Index bytes divided by matched unindexed object bytes |
| Total size change | `(indexed bytes − unindexed bytes) / unindexed bytes` |
| Write throughput ratio | Indexed throughput divided by control throughput |
| Memory | Section 7 |

Report both actual index bytes and total file-size change. Compression and metadata differences can make them diverge.

### Edition control

Measure two distinct comparisons.

1. **Edition overhead.** Compare G's unindexed writer with the candidate's unindexed writer on identical input.
2. **Index overhead.** Compare indexed and unindexed output on the same candidate revision.

Use separate pinned builds. Do not retain an old-edition write switch in production.

An unindexed candidate must emit the new current edition with no optional search sections, index construction or index reservations.

## 5. Reusable state

Store fixtures separately from benchmark results.

```text
<state>/
  manifest.json
  files/
    small/
    large/
  components/
    identity/
    history/
  controls/
```

Record the following in the versioned manifest.

- Producer revision, dependencies, edition and fixture version.
- Input checksum, seed, schema, field IDs and analyzer revisions.
- Row counts, ordering, input bytes and file checksums.
- Emitted coverage and range sizes.
- Predicate definitions, actual selectivity and expected answer digests.
- Detached component bindings and canonical controls.

Stage 2 validates compatibility before measurement. Reject unsupported editions, missing files, changed inputs and incompatible bindings.

Allow a different reader revision to consume compatible preserved state. Record producer and reader revisions independently.

Keep state immutable. Never store real input values in benchmark reports, diagnostics or committed history.

## 6. Stage 2 — Open and search

**Target.** Complete the default unprofiled read sweep in under 60 seconds on the calibrated reference host, excluding compilation.

Stage 2 performs no fixture construction, indexing, publication, PostgreSQL work or server startup.

### 6.1 Default file cases

Use the OTLP fixture for the complete timing matrix. Use custom files for focused policy and fallback checks.

| Case ID | Sizes | Cache | Paths |
|---|---|---|---|
| `open` | Small, large | Cold, hot | Indexed, unindexed |
| `text.rare` | Small, large | Cold, hot | Indexed, forced exact, unindexed |
| `text.phrase` | Small, large | Cold, hot | Indexed, forced exact, unindexed |
| `text.absent` | Large | Hot | Indexed, exact |
| `text.dense` | Large | Hot | Indexed, exact |
| `custom.selected` | Large | Hot | Indexed, exact |
| `custom.unselected` | Large | Hot | Natural exact fallback |
| `custom.disabled` | Large | Hot | Disabled policy over indexed bytes |

Use three distinct search paths where specified.

- **Indexed** uses compatible postings.
- **Forced exact** evaluates canonical values in the same indexed file.
- **Unindexed** evaluates canonical values in a genuinely unindexed file.

This isolates indexing benefit from differences in physical file layout.

For `text.dense`, use target selectivities of 1%, 10%, 50% and 90%. Report the first measured selectivity where indexed evaluation loses to exact evaluation beyond observed spread. If none exists, report the measured range.

Do not introduce an adaptive execution policy as part of this benchmark.

### 6.2 Detached component cases

| Case ID | Workload | Required control |
|---|---|---|
| `identity.hit` | Full binary trace ID and last-byte collision | Exact equality walk |
| `identity.miss` | Absent trace or conversation ID | Exact equality walk |
| `identity.batch` | Batch of 64 keys containing duplicates and misses | Canonical selection |
| `identity.links` | Duplicate links, hidden witnesses and visible siblings across hours | Visibility-first exact walk |
| `identity.conversation` | Midnight boundary, retry and missing ID | Exact conversation grouping |
| `history.shared` | Repeated prompt with increasing retries | Canonical occurrence walk |
| `history.rare` | Rare final term in shared history | Canonical occurrence walk |
| `history.restricted` | Hidden rows, disallowed roles and eligible later occurrence | Authorized canonical walk |
| `history.sensitive` | Default, explicit exact and opted-in indexed selection | Independently labeled markers |

Reuse the established [TASK-006 fixtures and semantics](../tasks/TASK-006-file-indexes.md). Include the repeated `B` and rare final `C` controls.

These cases measure detached readers and matching operations. They make no claims about production span storage, authorization discovery or agent retrieval latency.

### 6.3 Measurement boundaries

**Open**

Start before opening a fresh file handle. End when the production reader has established the required bindings and is ready to execute. Do not execute a search.

**Search**

Start with a bound reader and a prepared predicate. End when the complete matching selection or count is available. Consume the result and verify it outside the timed interval.

Cold search must begin from a newly bound reader with no retained posting blocks, decoded bodies or prior search results. Report binding work separately.

Use identical output requirements across indexed and exact controls. Do not compare an indexed count with an exact path that materializes complete records.

**Detached components**

Start from sealed immutable bytes and supplied bindings. Measure the declared lookup, expansion or matching operation through complete output. Exclude fixture construction.

### 6.4 Cache policy

Define cache states explicitly.

| State | Preparation |
|---|---|
| Reader-cold | Fresh reader and empty application-level caches |
| Page-cache-cold | Reader-cold plus verified eviction of relevant file pages |
| Hot | Reuse the reader where appropriate and warm the same operation before measurement |

For hot open, recreate the reader each iteration while retaining warm filesystem pages.

For Linux reference-host diagnostics, synchronize completed files before requesting `POSIX_FADV_DONTNEED` on page-aligned ranges. Rotate independent file copies when needed and verify residency before accepting a page-cache-cold observation.

[`POSIX_FADV_DONTNEED`](https://man7.org/linux/man-pages/man2/posix_fadvise.2.html) is advisory. Successful advice and file rotation alone do not establish eviction.

Keep platform-specific cache preparation outside production code. Preserve the portable reader-cold measurement on all supported hosts. Report physical cold evidence as unavailable wherever it cannot be established.

Do not claim L3 residency or eviction. Do not flush the host globally or generate synthetic memory pressure.

### 6.5 Measurement plan

Use a fixed plan owned by the runner.

| Phase | Initial budget |
|---|---:|
| State validation and worker preparation | 4 s |
| Cold open and selective operations | 12 s |
| Hot file operations | 24 s |
| Detached component operations | 10 s |
| Structural checks and reporting | 5 s |
| Contingency | 5 s |

**Hot operations**

- Warm each variant for 50 ms.
- Measure three 200 ms windows.
- Execute serially, with one outstanding operation.
- Alternate indexed and exact variants across windows.
- Record completed operation count, actual elapsed time and each window's distribution.

**Cold operations**

- Collect five independently prepared observations per variant.
- Record every observation, median and range.
- Exclude cache preparation from operation latency and include it in sweep elapsed time.

Use bounded HDR histograms for repeated operations. Report p50 and p99 with sample counts. Suppress p99 below 1,000 completed operations and mark it `INSUFFICIENT_SAMPLES`.

For low-frequency cases, provide a focused invocation using longer declared windows to collect adequate tail evidence.

**The one-minute target and statistically useful p99 for every cold or expensive operation cannot both be guaranteed.** Preserve measurement integrity. Never shorten windows silently, discard slow completions or manufacture percentiles.

Calibrate the complete sweep on the first authorized run. If the default matrix exceeds its budget, move extended repetitions and physical cold diagnostics to focused cases. Retain all default functional coverage and publish the actual elapsed time.

Profiling and exact allocation replays have separate budgets.

## 7. Metrics and memory

Every case record contains the following fields, with an explicit evidence status where a reading requires a separate replay.

| Reading | Collection |
|---|---|
| Latency p50/p99 | Clean timed operations |
| Sample count and spread | Per-window observations |
| Opening RSS | Worker after fixture preparation |
| Peak RSS | Worker process high-water mark |
| Per-operation heap peak | Isolated allocation replay |
| Retained bytes after drop | Signed live-byte delta after operation cleanup |
| Cumulative `alloc_space` | Successful requested allocation bytes |
| Cumulative `alloc_objects` | Successful allocation count |
| `inuse_space`, `inuse_objects` | Live allocation totals after cleanup |
| Governed memory | Existing reservation peak and outstanding grants |

### 7.1 Clean timing

Use the production-equivalent allocator and normal execution path. Disable heap sampling, detailed work collection and per-allocation accounting.

Collect process memory separately from latency. Use fresh worker processes where independent RSS high-water marks are required.

Never infer an operation's heap peak by subtracting two process RSS readings.

### 7.2 Exact allocation replay

The existing sampled heap profiler cannot establish exact per-operation peaks.

Extend the benchmark-only allocator accounting at `wyrd-benchmark`. Reuse the server's mimalloc accounting pattern in the isolated worker.

Repeat this procedure for each case.

1. Prepare the fixture, runtime, reader and output accounting.
2. Drain unrelated work and establish live allocation baselines.
3. Reset the operation's peak and cumulative counters.
4. Execute one complete operation.
5. Consume and drop its result and temporary state.
6. Wait for operation-owned cleanup.
7. Record maximum live bytes above baseline, signed retained delta, cumulative allocated bytes and object count.

Account for allocation, zeroed allocation, deallocation and successful reallocation across participating threads. Exclude failed allocations and profiler bookkeeping.

Repeat five times and report individual observations and median.

Keep exact allocation replay separate from clean latency and sampled profiling. It measures requested heap allocations, excluding allocator fragmentation, filesystem cache and memory mappings.

### 7.3 Heap profiles

Reuse `wyrd_benchmark::heap` with mimalloc in the worker. The existing capacity driver's `SampledSystem` allocator is unsuitable as a proxy for the storage worker.

Capture baseline and post-operation pprof snapshots.

| Sample type | Meaning |
|---|---|
| `alloc_space` | Estimated cumulative allocated bytes |
| `alloc_objects` | Estimated cumulative allocated objects |
| `inuse_space` | Estimated retained bytes |
| `inuse_objects` | Estimated retained objects |

Use the existing pprof workflow. Treat sampled values as attribution evidence. Short operations may generate no samples.

## 8. Structural regression checks

Run one untimed, instrumented verification pass outside the clean measurement windows. Reuse existing work counters and grants.

Every zero-work assertion requires a positive control demonstrating that its counter works.

| Invariant | Required evidence |
|---|---|
| Bounded open | Index binding operations and scratch remain constant as unrelated directory populations grow |
| Selective term | Positive posting reads and zero original body decodes |
| Selective phrase | Positive position reads and zero original body decodes |
| Exact control | Identical answers and positive canonical body evaluation |
| Missing term | Zero source decodes and zero occurrence expansion |
| Disabled or uncovered field | Zero posting reads and positive exact evaluation |
| Repeated prompt | Increasing retries at fixed unique text leaves indexed analyzer work unchanged |
| Rare history term | Reads only required posting and reverse-map ranges |
| Restricted evidence | No unauthorized winners or hidden-only statistics lookup |
| Sensitive fields | No default sensitive-only postings or extraction during unrelated covered searches |
| Unindexed writer | No optional layouts, index work or reservations |
| Cleanup | No outstanding operation-owned reservations after completion |

Distinguish bounded index binding from general Vortex file metadata work. Report both independently.

A failed invariant invalidates the affected case. Missing evidence remains unavailable. Never interpret a missing counter as zero.

Keep corruption, cancellation, admission refusal, fallback atomicity and recovery in functional acceptance tests.

## 9. Diagnostics and profiling

Follow the ClickBench separation between clean measurements and diagnostic captures.

| Mode | Evidence |
|---|---|
| Unprofiled | Clean timings, RSS, correctness and separate structural checks |
| `--profile cpu` | Samply capture and `work_diagnostics.json` |
| `--profile heap` | Mimalloc pprof captures |
| `--profile both` | CPU and heap evidence from the same declared workload |

Run the complete verified unprofiled workload before profiling that revision.

### Work diagnostics

Extend the [ClickBench work diagnostics](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/work_diagnostics.rs) pattern.

For each case, variant, repetition and operation, preserve stable identities and evidence completeness. Direct worker operations can use explicit operation IDs. Reserve trace-context correlation for server-backed measurements.

Record the following readings.

- Logical bytes touched and physical range-request bytes.
- Range-read count.
- CRC32C bytes hashed.
- Directory pages, posting blocks and reverse-map blocks read.
- IDs, positions, frequencies and lengths decoded.
- Original bodies decoded.
- Occurrences expanded.
- Tokens analyzed.
- Sensitive values extracted.
- Reservation peak and outstanding bytes.
- Stage durations in nanoseconds.

Use applicable stages from open, bind, lookup, posting traversal, position evaluation, occurrence expansion, exact evaluation, encoding, compression and finalization.

Reuse `wyrd_benchmark::record_timing` and existing work-counter owners. Avoid parallel timers or duplicate counters.

Represent unavailable and partial evidence explicitly, following ClickBench's `EvidenceStatus` convention. Keep detailed captures outside clean timing.

## 10. Records and reporting

Use this local results directory.

```text
target/benchmarks/bifrost/vortex/<run-id>/
  record.json
  summary.md
  work_diagnostics.json
  profiles/
```

Generate diagnostic artifacts only when requested.

Extend the existing readers.

- `capacity report` renders all measurements, case statuses and structural checks.
- `capacity compare` compares equivalent storage records and reports repetition spread.
- `capacity profile` reads samply captures.
- `pprof` reads heap captures.

Record the build, revision, dirty state, host, resources, dependencies, fixture identity, cache evidence, coverage and operation counts.

Reject comparisons with incompatible inputs, measurement boundaries, cache states or coverage. Cross-edition comparisons explicitly permit the intended edition difference.

Treat differences inside repetition spread as **no measured change**.

Document every new reading in [the benchmark guide](../../../../benchmarks/README.md) and test it at its owner. Keep these diagnostic records local unless a separate history-publication contract is approved.

## 11. Acceptance

Require all of the following for runner acceptance.

- Both stages operate independently through mise.
- Saved state reopens without builders or source ingestion.
- Indexed, forced-exact and genuinely unindexed answers agree.
- The candidate preserves the required edition and coverage behavior.
- Structural regressions invalidate affected cases.
- Clean timings remain independent of profiling and allocation replay.
- Memory readings distinguish RSS, governed memory, transient heap and retained heap.
- `capacity report`, `compare` and `profile` expose their respective evidence.
- Production builds contain no benchmark-only instrumentation.
- The default Stage 2 sweep demonstrates the timing target on the calibrated host, or explicitly records the unresolved limitation.

### Qualification boundary

This runner provides diagnostic evidence for TASK-008. It does not establish the REQ-014 performance limits or replace [REQ-023](../spec.md#req-023--milestone-checks-and-final-qualification).

At the first reviewed joint TASK-008/009 checkpoint, [TASK-013](../tasks/TASK-013-log-search.md) retains its separate matched milestone comparison:

```bash
mise run benchmark:bifrost:clickbench -- --files 15 --runs 3 --verify
```

Full ClickBench, durable publication costs, 100M-row SearchBench comparisons, physical generalization and Exgentic remain with their approved owners.
