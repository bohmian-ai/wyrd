# Verification and Gateway benchmarks

Status: finalized

One change packet covers Verification L1, Gateway L1, the public Gateway
comparison and repository-wide L2 removal. Keep the three benchmark
commands independently runnable. Verify the implementation on macOS
arm64 and reserve official measurements for Linux.

| Operator question | What the packet delivers |
|---|---|
| How fast is verification alone and under load? | [Seven routine cases](#seven-routine-cases) covering the empty engine, three direct SDKs, durable queued work and simultaneous direct and queued traffic. |
| What does Gateway add to each request? | [Five routine cases and three targeted controls](gateway.md#gateway-l1) covering buffered responses, streaming, message size and payload capture. |
| How does Wyrd compare with other gateways doing equivalent work? | An [on-demand leaderboard](gateway.md#public-gateway-leaderboard) with reproducible buffered and streaming results for Wyrd, LiteLLM Proxy, Maxim Bifrost and Kong AI Gateway. |
| What tooling remains? | One L1 registry, launcher, build, clocks, readers and profiling workflow. [Remove live L2](#repository-wide-removal) across Verification, Gateway and Bifrost while preserving historical readers and ClickBench. |

## What a developer runs

| Planned invocation | Workload | Scheduled warmup and traffic |
|---|---|---:|
| `mise run benchmark:l1:verification` | Seven Fast cases | 4 min 40 s |
| `mise run benchmark:l1:gateway` | Five Fast cases | 3 min 20 s |
| `mise run benchmark:gateway:leaderboard -- --smoke` | macOS functional check, 5 requests/s, unranked | 70 s |
| `mise run benchmark:gateway:leaderboard` | Linux comparison, starting at 200 requests/s | 6 min 40 s at the pilot settings |

These are calculated budgets. Builds, setup, drain, log checks, cleanup
and reporting add time. Neither L1 command starts a competitor stack.
Both offer build-free listing, focused selections, Full with `--soak` and
opt-in profiling. Gateway also retains diagnostic `--pace`.

The [launcher](../../../../scripts/benchmarks/l1.sh) already sends both
categories through [one sweep owner](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/main.rs#L109-L114).
For example, selecting the two 64 KiB Gateway cases sends authenticated
requests through [the existing driver](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/run.rs#L833-L855)
to the same local upstream. One records metadata and the other also
records bodies. The report should explain the extra CPU, memory and drain
time at matched load. Reuse that driver and extend its evidence checks.
The leaderboard needs a fixed arrival rate and client-visible timings
across products. Replaying all five internal cases would multiply the
cost without answering that comparison.

## Integrated acceptance

1. **Prove the workload boundaries first.** Hold one queued Assert through
   window close and [verify durable credit](#first-proof-and-invalidation).
   For Gateway, compare the 64 KiB metadata and payload cases at the same
   offered rate using diagnostic pacing. Show that the evidence distinguishes
   capture work and catches a missing payload even when the client receives
   a valid answer.
2. **Verify both L1 suites before retiring L2.** Require the
   [seven-case Mac run](#task-acceptance-on-macos) before merging the new
   Verification default. Verify Gateway's five routine cases on Fast and
   Full, targeted selection, pacing, CPU and heap diagnostics, saved
   reports and comparison refusals. Check [sample floors, capture integrity and
   drain](gateway.md#l1-validation-requirements) independently for Gateway.
   Preserve the shared scheduler and surviving consumers before deleting
   their L2 owners. Reuse passing evidence after removal and repeat checks
   affected by the deletion.
3. **Pass the [leaderboard smoke on macOS](gateway.md#macos-smoke).**
   Exercise all four real gateways sequentially and the provider-only
   control in both modes. Verify authorization, routing, answers, usage,
   persistent logs and cleanup. Regenerate both unranked tables from saved
   records. A skipped product or failed control leaves acceptance open.
   This check can proceed independently of L2 removal.

The packet closes with evidence for both L1 suites, the macOS leaderboard
smoke and L2 retirement. The [Linux pilot](gateway.md#linux-pilot-and-official-runs),
official baselines and website publication require separate authorization.
Validate the pilot before freezing the method or publishing rankings.
No speed or memory advantage is assumed.
[Optimization follows measurement](../../../initiatives/verification-engine/roadmap.md).

## Shared cutover

Keep both current L1 entry points and saved records usable between merges.
Switch the registry, launcher, help, report labels and history checks for
each category together. A Fast run, a subset or a diagnostic must never
be mistaken for a qualifying Full sweep. Only Verification requires the
confirmed queue reference and designated Linux host. Preserve Bifrost
L1 eligibility under its own clock rules. Keep the leaderboard opt-in
and exclude it from routine builds, L1 history and CI performance gates.

## Task acceptance on macOS

The [same L1 harness](../../../../benchmarks/README.md#prerequisites) runs on
macOS arm64 and Linux. Use the same optimized build, fixtures, load,
clocks and integrity checks for each L1 case. Record actual host resources
and placement. Only the [leaderboard smoke](gateway.md#macos-smoke)
reduces the offered rate for local acceptance.

When authorized, run `mise run benchmark:l1:verification` on macOS.
Retain the local sweep and regenerate its report from saved records.
Verify that all seven Fast cases ran through all three measured windows,
including both foreign SDKs and simultaneous direct and queued traffic.
Check sample counts, outcomes, durable reconciliation, drain and cleanup.
The existing one-case smoke and build-free listing cannot prove this.
Exercise [profiling separately](#diagnostics-for-verification-and-gateway).

A valid run that correctly reports a missed latency target can establish
that the harness works. An invalid case leaves that proof open. The first
mixed result may be provisional. A comparison still requires confirmation
on the same host and clock.

Keep all Mac Verification records local, including Full runs. Test history eligibility
with recorded host metadata on the Mac. Reject a Mac sweep for official
history and a Mac queue reference for Linux calibration. Update the
[history rules](../../../../benchmarks/AGENTS.md) and runner together at
cutover. Establish the official queue reference, highest shared SDK rate
and qualifying Full results separately on the designated Linux host.

## Seven routine cases

The initial loads below are agreed test settings. Achievable rates remain
unmeasured. Direct requests must meet **client p99 < 2 ms** and
**server p99 < 500 µs** in every measured window, including under mixed load.

| Case | How to drive it | What to report |
|---|---|---|
| Rust engine c1 | One Rust task runs an empty Verifier in process. Start the next immediately after each result. | Time per execution, p99 and executions/s on one serial path. |
| Rust engine c64 | 64 Rust tasks repeat the same empty Verifier on one shared engine, one execution at a time per task. | Total executions/s, CPU/execution and scaling over c1. |
| Direct Rust | 64 async callers, one open request each at most. Schedule 3,000/s total. | Rust round trip and server time. |
| Direct Python | 64 Python client threads with the same schedule and limit. | Python round trip including conversion, and server time. |
| Direct TypeScript | 64 Promise loops in one Node process with the same schedule and limit. | TypeScript round trip including native dispatch and conversion, and server time. |
| Queued Rust | Keep 64 jobs outstanding. Replace each only when its durable completion is confirmed. | Unique durable completions/s at depth 64, queue wait and submission-to-commit p99. |
| Mixed Rust | On one server repeat the direct Rust schedule alongside a queue paced at 50% of the [solo baseline](#mixed-load-baseline). Allow up to 64 direct calls and 64 outstanding queued jobs simultaneously. | Compare with direct Rust alone. Both latency limits must hold while queued work keeps up and evidence drains. |

## Engine speed

Use [VerificationEngine::execute](../../../../crates/vala/vala-verify/src/engine.rs#L565)
with an already resolved empty Verifier, real graph execution and bounded
in-memory resources. No inputs, steps, checks, models or tools. Require
the [normal inconclusive result](../../../../crates/vala/vala-verify-eval/src/graph/tests/inputs.rs#L446)
and a distinct execution identity. Consume every result and verify recording
counts. No special empty-graph bypass. Hold the runtime worker count fixed
at 16 worker threads for both cases. Report the thread count separately
from the number of concurrent tasks.

This isolates engine dispatch, planning, judgment and result construction
from HTTP, SDKs, PostgreSQL and Scribe. Report engine executions/s separately
from hosted requests/s and durable jobs/s. The cited 75k/s figure needs
a matching workload and boundary before comparison. Neither c64 nor that
reference establishes maximum throughput. Probe additional concurrency
when searching for a plateau.

These are new engine-only cases. Preserve the existing hosted Agent c1/c64
identities and results. Use the existing L1 selection, recording and
profiling workflow. Keep the engine build out of the thin capacity driver's
dependency graph. Keep in-memory adapters with the engine workload and
test support out of the measured server.

## Hosted workload and pass criteria

Use one warm server, one tenant, reused authenticated connections and a
fixed 2 KiB JSON input with one Assert. Alternate known passing and failing
inputs. Use normal SDK calls, authorization, recording, PostgreSQL and
Bifrost where the path requires them. Each solo SDK runs independently.
Use the same host and loopback network for the initial baseline. Report
server, driver, database and storage placement and actual usage. The
16-vCPU / 32-GiB configuration sizes the server without enforcing a hard cap.

On [the closeout revision](../../../completed/2026/verification-engine-closeout.md),
the [L1 registry](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/cases.tsv#L7-L20)
still runs five hosted Agent cases. The [L2 fixture](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/workload.rs#L59-L74)
checks four assertions. Neither measures the routine single Assert. Give
that workload its own identity across all three SDKs, queue and mixed.
Keep the existing [canonical version](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/mod.rs#L78-L80)
and selectors attached to their original Agent work. A comparison must
reject a workload change even if the offered rate matches.

- **Client p99 < 2 ms.** Time the public call through the usable result,
  including serialization, transport, server and decoding. Also require
  scheduled arrival to usable result under 2 ms at p99, so a late driver
  cannot hide delay. Preserve [both SDK timings](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/mod.rs#L550).
- **Server p99 < 500 µs.** Measure each direct request from the
  [outer HTTP timer](../../../../crates/wyrd/wyrd-server-http/src/middleware/metrics.rs#L42)
  through encoded response handoff, including authorization, body decoding,
  the Assert, evidence staging and response encoding. The existing
  [inner timer](../../../../crates/wyrd/wyrd-server-verification/src/control/service.rs#L751)
  ends before JSON encoding. Keep it for diagnosis. Never subtract percentiles.
- **Both paths must keep up.** Keep scheduled times when a lane is busy.
  Missed arrivals, refusals, errors, wrong outcomes, lost evidence or a
  growing job or Scribe backlog disqualify a rate. Reconcile direct and
  queued identities after drain. Count late completions separately. For
  mixed, compare admitted and settled rates with opening and closing work
  outstanding. A short queue at the end of drain alone proves nothing.

64 is a client limit in paced cases. At 3,000/s it does not require 64
simultaneous calls. Record actual concurrency. The current default server
limits are [256 direct permits](../../../../crates/wyrd/wyrd-server-verification/src/hosted/mod.rs#L172)
and [64 queued slots](../../../../crates/wyrd/wyrd-server-verification/src/runtime.rs#L318).
Record effective settings and leave them unchanged across comparisons.

## Full and targeted workloads

Full retains the existing [Agent workload](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/workload.rs#L69)
at Rust c1/c64 and 3,000/s per SDK, plus queued Agent checks. It runs one
Assert and two Agents with four local provider exchanges and two code calls.
For direct Agent work apply the 500 µs overhead goal after subtracting
overlapping model and tool intervals once per request. Show full elapsed
time separately. Keep SDK scaling, model isolation, additional engine
concurrency and queue depth probes selectable. Reconfirm the candidate
rate before publishing any performance claim.

## One registry, two clocks

The unpublished Bifrost handoff is the intended shared contract. This
checkout has [two registry statuses](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/cases.rs),
[shared step allowances](../../../../crates/wyrd/wyrd-capacity/src/experiment.rs)
and no L1 comparison reader. Reconcile with the incoming branch before
implementation. Extend those owners once. Keep listing build-free and
derive selection, order and required SDKs from the same registry.

| Invocation of `mise run benchmark:l1:verification` | Cases | Clock and use |
|---|---|---|
| Default | Routine | Fast, local iteration |
| `-- --soak` | Routine plus soak | Full, eligible for history on the designated Linux host |
| `-- --cases <ids>` | Exactly the requested cases | Fast by default. Full with `--soak`. Subsets stay local. |

Use the shared `Clock::Fast` and `Clock::Full` selection. Fast has
10 s warmup and 30 s measurement per case.
[`case_timing`](../../../../crates/wyrd/wyrd-capacity/src/experiment.rs#L222)
divides that into three 10 s windows, following the Bifrost read starting
point. Full retains 30 s warmup and three 30 s windows.
Change only those durations. Keep the pod shape, optimized binaries,
fixtures, concurrency, evidence, validity checks, drain and cleanup identical.
The seven routine cases have 4 min 40 s of warmup and measurement on
Fast and 14 min on Full. Additional Full cases, builds, setup, drain,
capture, teardown and reporting take extra time.

Measure the full command and its phases separately on a warm build. Compare
repeated unchanged runs within each clock. Check warmup stability, sample
floors per window and stream, driver saturation and residual background
work. Ten seconds needs at least 100 observations/s for a 1,000-sample
p99. If a window falls short, mark the case invalid and review its clock.
Never lower a floor or silently change load. Use Fast to decide what merits a
Full run. For Verification, only a clean, unprofiled, complete VALID Full sweep on the
designated Linux host with a confirmed mixed-load baseline qualifies
for history. Save the host, clock,
effective durations, coverage and mode in every
record. Reject cross-clock, incompatible host, fixture, load, build settings
or mode comparisons in `capacity compare`. Keep diagnostic runs local.
Treat differences within the repetition spread as no measured change.
For close decisions alternate independent matched runs and retain all
results. Three windows on the same server cannot establish run-to-run
noise. Each 5% capacity claim must also clear unchanged-run variation.

## Reduce cycle time without changing the workload

For an edit to hosted Rust Agent dispatch, the existing
`mise run benchmark:l1:verification -- --cases direct-verify-c64`
would exercise one 40 s Fast case plus preparation and cleanup. A mixed
change needs the mixed case and its matched control. Keep both SDKs in
routine coverage. Rust-only selections skip both SDK builds.

1. Keep the existing single dist build of server and driver. Validate
   selectors before expensive work. Build each selected SDK once through
   its owning task. Rust-only selections skip both native addons. Check
   the server's resolved features and rebuilt units for test contamination.
2. Reuse immutable fixture preparation and compatible provisioning where
   proven safe. [Direct recording](../../../../crates/wyrd/wyrd-server-verification/src/control/service/direct.rs)
   writes input, outcome and summary. No hosted verification case is
   read-only. Emptying the outboxes alone leaves WAL, history, caches and
   possible maintenance. Keep independent mutable state by default. Prefer
   a reusable pristine seed with isolated state per case if setup dominates.
3. A shared live boot would revise the [isolation decision](../../../completed/2026/l1-benchmark-protocol.md).
   Require a demonstrated clean boundary, independent per-step counters
   and evidence, and equivalent standalone, forward and reverse-order
   results before sharing. Only then use `Allowances::for_steps` to amortize
   setup and teardown. Mixed streams deliberately share a server within
   their single case. Keep unrelated work out of its measurement.

## First proof and invalidation

Start with one queued Assert. The [current driver](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/run.rs#L1908-L1919)
discards the execution ID on `submit`. Keep it through drain. HTTP 202
means the server has accepted work. Only a committed winning result
earns throughput credit. A correctly judged failing Assert also counts.

The [SQL owner](../../../../crates/wyrd/wyrd-sql/src/queries/verification_settlement.rs#L47-L87)
distinguishes a new win, a replay and a stale claim **before** commit.
The [runner](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1116-L1122)
later treats both wins and replays as completed. Neither alone can count
new durable results. Preserve that distinction through successful commit
on both the [grouped path](../../../../crates/wyrd/wyrd-server-verification/src/group_commit.rs#L419-L475)
and the [single-job fallback](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L723-L807).
Count each newly applied execution once, even in a batch with replays.

| What happens to the same execution | Credit in the measured window |
|---|---|
| The server accepts it but settlement stays blocked through the end | Zero. If it commits during drain, reconcile it there. |
| The commit succeeds in the window and the reply is lost | One if the original commit was observed. Replaying the result adds zero. |
| The transaction rolls back or the lease is stale | Zero. Only a later successful winner can count. |
| Publication or authorized readback lags the observed commit | Keep its original window. Missing or contradictory evidence after drain invalidates the case. |
| A result exists but its commit window cannot be established | Mark the measurement invalid. Never assign it to the retry or the first successful read. |

Reuse the [lost-reply journey](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/settlement.rs)
and [retained SQL checks](../../../../crates/wyrd/wyrd-testing/tests/server_verification/pg_durable_verifier_work/selected_progress/visibility.rs#L170-L223)
as correctness controls. They do not time a benchmark. Use the
[existing benchmark recorder](../../../../benchmarks/AGENTS.md#adding-a-reading)
with bounded labels and no execution IDs in labels. Keep the existing
[runner histogram](../../../../crates/wyrd/wyrd-server-verification/src/runner.rs#L1097-L1122)
for diagnosis. It omits target loading and merges first wins with replays.
Replenish the 64 slots from
confirmed completions without polling each job. Use one clock per elapsed
interval. A slow observer can starve the queue, so show actual outstanding
depth and driver headroom before attributing a limit to the engine.
Probe other depths separately before claiming maximum capacity.

For hosted cases reconcile every offered request through drain. The
[current sample of eight](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/run.rs#L210-L219)
can diagnose Agent calls but cannot prove that every result was retained.
Check identities, expected alternating verdicts and reconstructed detail
in bounded batches outside timed traffic. Canonical work
requires four provider exchanges and two code calls. Exclude warmup,
retries, acknowledgements and drain-only work from measured completions.
A lost result, missing evidence, skipped work, invalid sample population
or unconfirmed cleanup invalidates the case. Keep the [initiative's per-case
objectives](../../../initiatives/verification-engine/design.md#required-benchmarks)
separate from record validity.

## Mixed-load baseline

Run Queued Rust before Mixed Rust in the routine sweep. Keep direct
traffic at 3,000 requests/s. Set the queue rate once for each matching
host, fixture and clock so a slower build faces the same load.

1. **First run.** Without a matching reference, use the valid solo case
   at depth 64 from this sweep. Divide unique durable completions across
   the three measured windows by their combined duration in seconds.
   Pace the queued stream at **half that rate**. Record the source and rate.
   Mark this mixed result provisional and keep the sweep out of history.
2. **Confirmation.** Repeat the solo measurement independently on the
   unchanged baseline build. Check that it sustains the original rate
   within measured run-to-run variation. Until confirmed, keep mixed
   results provisional and exclude them from comparisons.
3. **Later builds.** Reuse the confirmed rate unchanged, even when a new
   solo result differs. Report that result separately. Recalculating the
   mixed load on each build could hide a regression.

A mixed-only selection requires a saved reference. If neither a matching
reference nor a valid solo result is available, report mixed as unmeasured.
Never calibrate from a profiled or otherwise diagnostic run.

## Highest shared SDK rate

Use 3,000 requests/s as the first test point.
At that rate a Fast 10-second window schedules 30,000 calls per SDK,
across all 64 callers combined. Count every scheduled arrival. A slow
but correctly measured window can miss the latency target. A missing
population cannot establish a percentile. Report both outcomes clearly.

Keep rate discovery outside the daily sweep. On the same host and build,
raise or lower the rate and narrow the gap between the highest passing
point and the next tested failing point. Confirm the **same** passing rate
on all three SDKs with repeated independent Full runs. Report each SDK's
results, both rates, the limiting SDK or server, CPU and memory use and
the first missed objective. Limit claims to the tested workload and
resources. If the driver saturates first, publish only the highest
verified rate and leave
the server ceiling unknown. Report mixed Rust separately.

## Diagnostics for Verification and Gateway

Preserve the existing [profilers](../../../../crates/wyrd/wyrd-capacity/src/profile.rs)
and [reader workflow](../../../../benchmarks/README.md#profiling) on both
clocks, complete sweeps and explicit selections. Ordinary runs start no
profiler. `--profile cpu`, `--profile heap` and `--profile both` select
collectors. Bare `--profile` retains both. Profiling and Gateway `--pace`
stay local and diagnostic, even with Full. Missing tools or partial captures
must be visible separately from workload validity.

| Question | Evidence to preserve |
|---|---|
| Which process is using CPU? | Per-window OS CPU, opening/peak resident memory and server CPU per completed unit. Report driver, selected SDK and Verification Python worker costs separately where available. Keep worker children separate from the Python SDK. |
| Where is CPU spent? | Symbolized samply captures for server, driver and selected SDK processes. Preserve `capacity profile` thread filtering, source identity, symbol sidecars and flame graph support. CPU samples span warmup through the step, including gaps. Use phase timings to explain waits. |
| What allocated memory, and what remains live? | Preserve per-role pprof snapshots. `alloc_space` and `alloc_objects` estimate cumulative allocation volume and count, including freed objects. `inuse_space` and `inuse_objects` estimate live bytes and objects. These are sampled since profiling started, not exact per-request counts. Compare identical sampling scopes. |
| Why did RSS stay high? | Check opening, peak and available post-drain RSS against retained heap. Keep Gateway's governed, Scribe, Oracle, Forge and transport memory breakdown. Retained allocator pages can raise RSS without an increase in live objects. |
| Where is SDK overhead? | Keep client and binding phases, native module heap profiles, Python tracemalloc and Node V8 allocation profiles and live heap snapshots. Python tracemalloc snapshots show retained objects, not all transient allocation traffic. |
| Can a reading be explained later? | Retain per-window timing distributions, server phases, counters, sample counts, missing-data reasons, capture paths, and reports that regenerate from saved records without local profiles. Preserve raw local diagnostics for deeper inspection. |

[Profiled preparation](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/run.rs#L1365)
currently starts both foreign drivers. Make driver startup and SDK builds
follow the same case selection. A hosted Rust-only profile must include
server and driver without depending on either addon. For engine c1/c64,
profile the process that executes the engine and report its CPU and heap. Selecting one foreign
SDK must include that runtime and its native module. A sweep covering both
must retain both sets of evidence, attributed to the relevant cases.

Before cutover, check unprofiled, CPU-only, heap-only and combined modes,
plus a missing collector. Inspect a real symbolized CPU report and readable
heap samples for each applicable role when authorized. Check that unselected
collectors stay off, failed captures are marked incomplete, profiles remain
outside history, and diagnostics survive removal of L2. A valid workload
with an incomplete profile does not establish profiling support.

Examples of the existing diagnostic interface to preserve on both clocks
follow. These examples do not authorize a run.

```sh
mise run benchmark:l1:verification -- --cases direct-verify-c64 --profile cpu
mise run benchmark:l1:verification -- --cases direct-verify-python-r3000 --profile heap
mise run benchmark:l1:gateway -- --cases streamed-1kib-capture-metadata.c64 --profile both
```

## Repository-wide removal

Keep [Gateway L1 and its pacing dependencies](gateway.md#preserve-l1-diagnostics-before-removing-l2) working.
Remove all L2 execution for Verification, Gateway and Bifrost, including
tasks, smoke entry points, dispatch, calibration, exclusive flags, fixtures
and report paths that only serve live L2 runs. Reuse needed submission and
drain code in L1 first. Preserve historical record readability, ClickBench,
other L1 categories and shared machinery. Update guidance and checks at
cutover. Confirm functional refusal, loss and recovery coverage. Dedicated
overload/recovery, Gateway tenant contention and concurrent Bifrost
ingest/query/compaction measurements leave scope. No L2 replacement is
implied by the Full clock.

## Rust benchmarking references

- [rustc-perf](https://github.com/rust-lang/rustc-perf/blob/main/collector/README.md)
  supports narrowing local measurements to selected workloads and controlling
  repetitions. Keep the existing L1 selectors for focused editing.

- [The Rust Performance Book](https://nnethercote.github.io/perf-book/benchmarking.html)
  recommends representative workloads and recognizes variance in wall time.
- [Criterion](https://docs.rs/criterion/latest/criterion/struct.Criterion.html)
  separates warmup, sampling and measurement time.
  [Divan](https://docs.rs/divan/latest/divan/attr.bench.html#max_time)
  distinguishes measurement limits from time spent on external work.
  Neither prescribes a duration for a PostgreSQL-backed server sweep.
- [Cargo timings](https://doc.rust-lang.org/cargo/reference/timings.html)
  identify work on the build critical path. Cargo's
  [resolver](https://doc.rust-lang.org/cargo/reference/resolver.html#features)
  can unify shared dependency features across selected packages.

Design approval grants no implementation, benchmark run or publication authority.
