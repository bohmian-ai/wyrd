---
id: SPEC-verification-benchmarks
revision: 2
status: approved
---

# Verification and Gateway benchmarks

## Approval boundary

Approve [one change](design/notes.md#integrated-acceptance) with three
independent commands and repository-wide retirement of live L2 benchmarks.
Developers get short L1 runs with the same work and integrity checks as
longer runs. The [competitive comparison](design/gateway.md#public-gateway-leaderboard)
uses one shared workload. Neither L1 command builds or runs competitors.

| Command | Question | Scheduled warmup and traffic |
|---|---|---:|
| `mise run benchmark:l1:verification` | How fast is the engine, how long does each SDK wait, and can direct and queued work keep up together? | 7 Fast cases, 4 min 40 s |
| `mise run benchmark:l1:gateway` | What do concurrency, streaming, larger messages and capture cost? | 5 Fast cases, 3 min 20 s |
| `mise run benchmark:gateway:leaderboard -- --smoke` | Can all four gateways and the provider control complete equivalent work on one Mac? | 10 runs, 70 s |
| `mise run benchmark:gateway:leaderboard` | At equal load on Linux, how much latency does each gateway add and how much memory and CPU does its stack use? | 10 runs, 6 min 40 s at the initial pilot settings |

**Accept the harness on macOS arm64.** Require both L1 suites, working
diagnostics, safe L2 removal and the unranked leaderboard smoke. The
budgets exclude build, setup, drain, checks, cleanup and reporting. A
valid measurement can miss a performance goal. Approval grants no run
or publication permission. The [Linux pilot, official baselines and
optimization](../../initiatives/verification-engine/roadmap.md#delivery-order)
come later. No speed, memory or release claim follows from acceptance.

## Verification L1

### REQ-001 · Measure the engine in isolation

Run the same resolved empty Verifier through the real
[`VerificationEngine::execute`](../../../crates/vala/vala-verify/src/engine.rs#L565)
on 16 worker threads with bounded in-memory resources. Include planning,
execution, judgment and result construction. Exclude SDK, HTTP, PostgreSQL
and Scribe. No inputs, steps, checks, models, tools or empty-graph shortcut.
Consume every result. Check distinct execution identities, inconclusive
verdicts and recording counts.

| Case | Load | Result |
|---|---|---|
| Rust c1 | One task starts again immediately after each result | Time per execution, p99 and executions/s |
| Rust c64 | 64 tasks share one engine, one execution at a time per task | Total executions/s, CPU per execution and scaling over c1 |

Keep these units separate from hosted requests/s and durable jobs/s.
Neither concurrency point establishes a maximum or validates 75,000/s.

### REQ-002 · Measure each SDK and the whole server request

All five hosted cases use one warm server per case, one tenant, reused
authenticated connections, a fixed 2 KiB JSON workload and one Assert.
Alternate known passing and failing inputs. Exercise normal authorization,
recording, PostgreSQL and Bifrost on their real paths. Use loopback on one
host for the initial baseline. Record actual resource use, placement and
effective limits alongside the 16-vCPU / 32-GiB server configuration.

Run **Direct Rust**, **Direct Python** and **Direct TypeScript** separately.
Schedule 3,000 requests/s **total per case** across 64 Rust async callers,
64 Python threads or 64 Promise loops in one Node process respectively.
Allow one outstanding call per caller. Retain scheduled times, actual
concurrency, lateness, misses and every offered arrival, including the
30,000 scheduled in each 10 s window.

Judge these three p99s separately in every direct window, including Mixed.

| Start | End | Strict goal |
|---|---|---|
| Public SDK invocation | Usable result, including conversion, transport and decoding | < 2 ms |
| Scheduled arrival | Same usable result, including driver delay | < 2 ms |
| [Outer HTTP arrival](../../../crates/wyrd/wyrd-server-http/src/middleware/metrics.rs#L42) | Encoded response handoff, including authorization, decode, Assert, evidence staging and encoding | < 500 µs |

Retain both SDK return and fully materialized result times. Include late
responses in the latency population of their scheduled window, even when
they earn no in-window throughput credit. Keep the inner server timer for
diagnosis. Never subtract percentiles.
Equality misses a strict goal. Insufficient precision cannot establish a pass.

### REQ-003 · Count durable completions once

**Queued Rust** keeps 64 jobs outstanding, replacing each on confirmed
durable completion without polling individual jobs. Retain the execution
identity [currently discarded at submission](../../../crates/wyrd/wyrd-capacity/src/bin/capacity/verification/run.rs#L1915)
through drain. Report unique durable completions/s at depth 64, queue wait,
submission-to-commit p99, actual depth and driver headroom. Use a single
clock for each elapsed interval.

Prove this boundary first with one queued Assert. Hold settlement past the
window and observe zero credit despite HTTP 202. On both grouped settlement
and single-job fallback, credit each [new winner](../../../crates/wyrd/wyrd-sql/src/queries/verification_settlement.rs#L47-L87)
only in its observed successful commit window. A correctly failing Assert
counts. A lost reply followed by replay still earns one credit, including
in a batch containing other wins. Rollback, stale claims, retries and
replays earn none. Later publication cannot move credit. An unknown commit
window invalidates the measurement. Reuse the [settlement controls](design/notes.md#first-proof-and-invalidation)
and observe the actual benchmark counts.

### REQ-004 · Hold mixed traffic constant across builds

**Mixed Rust** runs Direct Rust and paced queued work simultaneously on
one server, up to 64 outstanding on each path. Compare direct latency with
Direct Rust alone. Report both streams separately, including admissions,
settlements, opening and closing outstanding work and job and Scribe
backlogs. Disqualify a rate for any missed arrival, refusal, error or lost
evidence. Use admission and completion counts with the backlog trend
during each window to distinguish work in flight from a growing backlog.
Sustained growth on either path fails the rate even if the final drain
succeeds. If the evidence cannot distinguish them, leave the rate unproven.

Run Queued before Mixed. Without a matching reference, use the valid solo
case from this sweep. Divide unique measured completions by total measured
seconds, then offer half that rate. Save source and rate. This first result
is provisional. Repeat the solo run on the unchanged build. Confirm only
if it sustains the original rate within independently measured run-to-run
variation for that build and setup. The repeat cannot set its own tolerance.
Without that evidence keep the reference provisional.

Once confirmed, hold the rate fixed across builds for that host, fixture
and clock. Exclude provisional results from comparison and history.
Mixed alone needs a matching saved reference. With no eligible source,
report Mixed as unmeasured. Diagnostics cannot calibrate a run.
Show that independent confirmation permits comparison, a slower subsequent
solo result leaves the offered load unchanged and a mismatched reference
cannot set the pace.

## Gateway L1

### REQ-013 · Isolate the cost of gateway work

Keep the [existing selectors](../../../crates/wyrd/wyrd-capacity/src/bin/capacity/cases.tsv#L21-L28)
and [HTTP driver](../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/run.rs#L833-L855).
Each client uses its own credential and a reused connection through the real
Gateway to an immediate local upstream. Validate each chat completion before
starting the next. No SDK or live model is required.

| Routine case | What the developer can compare |
|---|---|
| Buffered 1 KiB each way, metadata, c1 | Warm authentication, authorization, routing, admission, translation, accounting and handoff for one client. |
| Same, c64 | Throughput, CPU per completion, queue delay and added p99 under 64 clients. |
| Streamed 1 KiB request, metadata, c64 | A burst of 32 data events. Separate server head handoff, first complete event at the client and final frame. |
| Buffered 64 KiB each way, metadata, c64 | Cost of increasing both message sizes together. |
| Same, payload, c64 | Extra work to capture both bodies. Compare bytes, CPU, RSS, throughput, latency and drain with large metadata. |

Keep the c1 versions of streaming and both large exchanges targeted.
Full repeats the same five routine cases. For each successful request,
subtract the union of provider waits up to each server handoff from elapsed
time to that handoff, then calculate p99. Show both stream handoffs and
client elapsed separately. Preserve [phase evidence](design/gateway.md#what-each-comparison-tells-us)
including overlapping waits, relay, residual time and post-handoff capture.
Gateway validity carries no 500 µs target. Two concurrency points cannot
establish maximum throughput.

### REQ-014 · Detect lost work behind a successful response

For each window reconcile offers, validated answers, timings and staged
captures through drain. Verify the expected metadata and payload policy
by request identity, including both bodies when enabled. A malformed
stream, missing or shed capture, wrong body, unaccounted request or drain
timeout invalidates the case. Show peak backlog and drain on both clocks.

With [`--pace`](../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/run.rs#L883),
apply one requested rate across selected cases within each client limit.
Report sent-request lateness, capped and missed arrivals, and post-drain
memory by owner. Mark records and tables diagnostic even without profiling.
First compare the two 64 KiB cases at equal pace. Demonstrate that a valid
answer with a missing payload fails and that the report distinguishes
capture cost at matched load.

## Shared L1 guarantees

### REQ-005 · Select only the work requested

Extend the [shared L1 registry and launcher](../../../scripts/benchmarks/l1.sh)
once, reconciling the [Bifrost handoff](design/notes.md#one-registry-two-clocks)
with the checkout. Listing, validation, order, clock and required SDKs
must agree so a listed case runs the advertised workload without extra
builds. `--list-cases` builds and runs nothing. Reject invalid selectors
before expensive preparation.

| L1 selection | Cases | Warmup and measured windows per case |
|---|---|---|
| Default | Seven Verification or five Gateway routine cases | Fast, 10 s then 3 × 10 s |
| `--soak` | Routine plus soak | Full, 30 s then 3 × 30 s |
| `--cases <ids>` | Exactly those cases in requested order, including targeted cases | Fast, or Full with `--soak` |

Preserve the original hosted Agent identities and selectors. The complete
Verification Full sweep adds Rust Agent c1/c64, Agent at 3,000/s per SDK
and queued Agent checks.
Verify one Assert, two Agents, four local provider exchanges and two code
calls. For direct Agent overhead apply the 500 µs goal after excluding
the union of model and tool intervals per request. Show full elapsed time
too. Preserve the [targeted SDK, Rust concurrency and model selectors](../../../crates/wyrd/wyrd-capacity/src/bin/capacity/cases.tsv#L12-L20).
Additional engine concurrency and queue depth probes also require explicit selection.

### REQ-006 · Preserve comparable work and isolation

Change only warmup and measurement durations between clocks for the same
case. Keep fixtures, concurrency, resource settings, evidence and
[lifecycle deadlines](../../../benchmarks/README.md#the-case-clock) otherwise
identical. Preserve the [single optimized server and driver build](../../../mise.toml#L849-L861)
so the measured server compiles once without test features. Check resolved
features and rebuilt units. Keep the engine workload out of the thin
driver's dependencies. Build each selected native SDK once
and start only selected runtimes, including when profiling. Gateway and
Rust-only selections skip both SDK builds.

Reuse immutable preparation. Each hosted case writes evidence. Isolate
servers, clients, PostgreSQL, WAL, storage and counters between cases unless
[clean boundaries and order independence](design/notes.md#reduce-cycle-time-without-changing-the-workload)
are demonstrated with independent counters and equivalent standalone,
forward and reverse results. Measure warm-build elapsed time and phases
through cleanup and reporting. Check stability, saturation and residual
work on repeated unchanged runs within each clock before drawing performance
conclusions.

### REQ-007 · Reject incomplete evidence

Freeze completions at each window end. Exclude warmup and drain-only work,
report late completions separately and drain between windows. Reconcile
every hosted offer through cleanup. For Verification check exact identities,
verdicts and reconstructed detail in bounded batches outside timed traffic. Sampling
cannot prove retention. Keep [direct recording asynchronous and queued
settlement fenced](../../../architecture/wyrd-design.md#verification-progress-and-settlement).
Use the [benchmark recorder](../../../benchmarks/AGENTS.md#adding-a-reading)
with bounded labels. Add no production probe, public API or per-row read.

Preserve the [read budgets and proof](../../initiatives/verification-engine/design.md#read-and-wait-budgets).
Per published discovery page or terminal detail allow one HTTP request,
zero PostgreSQL statements, one Bifrost statement and one wave. Live detail
allows one HTTP request, one statement in each store and two waves. Warm
direct coordination adds zero storage reads. For changed reads verify
counts at 1 and 50 items and seeded query plans.

Require at least 1,000 samples per reported p99 per window and stream,
including Gateway c1 and each streaming handoff.
Preserve [host and driver limits](../../../crates/wyrd/wyrd-capacity/src/experiment.rs#L367-L406).
Judge load generation separately from engine CPU. A missed paced slot or
start-lateness p99 above 5 ms invalidates the window.
Keep [L1 integrity and lifecycle rules](../../../benchmarks/README.md#aggregates-and-validity).
Missing populations, skipped work, wrong or lost evidence, missed deadlines
or unconfirmed cleanup make a case INVALID. Never lower the load or floor
to rescue a case. Continue after failure only with confirmed cleanup.
On interruption or unconfirmed cleanup mark later cases NOT RUN with reasons.
Show performance goals separately from validity. No failed window can be
rescued by a pooled percentile.

### REQ-008 · Make results reproducible and comparable

Keep versioned local sweep and case records. `capacity report` must reproduce
the summary and full evidence without disposable artifacts. Include window
distributions, sample counts, phases, counters, effective durations, coverage,
mode, host, build, workload, resources, reference and reasons for missing
readings. Preserve pooled histograms and ratios of summed work and time.

`capacity compare` must reject invalid or incompatible records, including
different hosts, clocks, workload identities, fixtures, loads, build settings
or modes. Compare unrounded per-case values. Preserve the [spread rule](../../../benchmarks/README.md#L638-L646).
Overlapping repetition ranges mean “no measured change”. Without exact
ranges show the bounds and withhold a spread verdict. For close decisions
alternate independent matched runs and retain all results. A 5% capacity
claim must also clear unchanged-run variation.
Without comparable history report absolutes only.

### REQ-009 · Keep diagnostics usable

Preserve [CPU, heap, allocation and phase diagnostics](design/notes.md#diagnostics-for-verification-and-gateway)
for Verification and Gateway on both clocks, sweeps and subsets. Ordinary
runs start no profiler. Exercise `--profile cpu`, `heap`, `both`, bare
`--profile` (both) and a missing collector. Inspect symbolized CPU reports
and readable heap samples by applicable role. Distinguish the engine,
server, driver, SDK runtimes and native modules from Python workers.
Retain per-window CPU, CPU per completion, RSS, sampled cumulative and live
bytes and objects, Python tracemalloc and Node V8 evidence. Attribute samples
to their capture scope. Mark partial captures incomplete independently of
workload validity. A missing capture cannot prove profiling support.
Keep CPU filtering, symbols and flame graphs, opening and peak RSS, and
Gateway's post-drain governed, Scribe, Oracle, Forge and transport readings.
Compare sampled allocations over matching capture scopes including warmup.
Dividing whole-profile totals by measured calls alone misstates cost.

### REQ-010 · Retire all live L2 execution safely

Between merges preserve working L1 entry points, ClickBench, historical
readers and functional refusal, loss and recovery coverage. Switch each
category's selection, help, reports and history rules together. Before
deleting L2 owners, require both L1 proofs in REQ-011 and verify surviving
submission, drain and [Gateway pacing consumers](design/gateway.md#preserve-l1-diagnostics-before-removing-l2),
including Verification wait metrics and Bifrost UI fixtures. Preserve the
shared scheduler and its tests under the surviving L1 owner.

Remove Verification, Gateway and Bifrost L2 tasks, smoke entry points,
dispatch, calibration, exclusive flags, fixtures and live-only reporting.
Check the task list, CLI refusal and surviving readers. Retire dedicated
overload/recovery, tenant contention and concurrent Bifrost workload
measurements. Full does not replace them. Update guidance and checks
at removal. Preserve older records under their original meaning. Repeat
affected checks after removal, including both surviving Gateway consumers.
Reuse unaffected proof.

## L1 acceptance and history

### REQ-011 · Accept the harness on macOS

When authorized, run the real Verification default on macOS arm64 before
merging the new default. Require seven VALID cases with three measured
windows each, both language bindings, concurrent mixed traffic,
reconciliation, confirmed cleanup and regenerated reports. A provisional
first Mixed run is acceptable here. Listing and smoke
alone are insufficient. Separately verify Full selection and actual direct
and queued Agent work, including fanout and retained evidence. Focused
checks suffice. Verify diagnostics, comparison and calibration decisions.
Use recorded host metadata to prove that even clean Mac Verification Full
results stay local and cannot calibrate Linux.

Run all five Gateway routine cases on Fast and Full on macOS. Require VALID
cases on both clocks, including independent sample and capture checks.
Show that a shortfall at either stream handoff invalidates its window
even when the other has enough samples.
Exercise targeted selection, pacing with profiling, CPU and heap evidence,
regenerated reports and refusal of cross-clock comparisons. Show that
capped or missed arrivals and excessive lateness fail the paced run.
Neither suite requires an official Linux run for acceptance.

### REQ-012 · Qualify L1 history by category

For Verification and Gateway, only complete, unprofiled VALID Full sweeps
from one clean commit qualify for [history](../../../benchmarks/README.md#history).
Verification also requires the designated Linux host and a confirmed matching
queue reference. Gateway requires neither. Keep Fast, explicit selections,
smoke, pacing diagnostics and profiles local. Preserve Bifrost L1 eligibility
under its own clock rules. Test eligible and ineligible records through
the history decision.

For a later authorized [shared SDK rate search](design/notes.md#highest-shared-sdk-rate),
support testing rates above and below 3,000/s outside routine sweeps.
Bracket the highest passing rate with the next tested failure on the same
host and build. Confirm the same passing rate independently on all three
SDKs in repeated Full runs. Report both rates, each SDK, limiting resource,
CPU, memory and first missed objective. If the driver saturates first,
leave the server ceiling unknown. Report Mixed separately. Limit claims
to the measured workload and resources.

## On-demand Gateway leaderboard

### REQ-015 · Give every product the same requests

The separate leaderboard command runs Wyrd, LiteLLM Proxy, Maxim Bifrost,
Kong AI Gateway and a provider-only control in buffered and streaming modes.
Keep it out of routine builds, L1 history and CI performance gates. Use one
deterministic simulated provider, reused connections and the same scheduled
sequence of synthetic callers and [document questions](design/gateway.md#one-document-question-two-ways-to-receive-the-answer).
Target 8,000 input tokens per question across instructions, history, retrieved
passages and question (500, 1,500, 5,500 and 500). Use no tenant data,
live provider secret or billable traffic.

| Mode | Provider response for the same 300-token answer | Client observation from scheduled send |
|---|---|---|
| Buffered | One JSON response at 1.18 s | Complete usable answer |
| Streaming | First content at 200 ms, then 49 chunks 20 ms apart, usage and `[DONE]` | First content and completion separately |

Run one product stack at a time. Start it once, drain and reconcile
between modes, separate their records, report carried memory and tear
down before starting the next product. Separate warmup from measurement.
Validate every scheduled answer through completion, including finish and
usage. A failed control cannot support a comparison.

### REQ-016 · Prove authorization and logging parity

Use the [product configurations](design/gateway.md#equal-work-is-required-to-rank)
with model-scoped access, normal accounting and audit, and persistent
metadata logging. Disable response caching, retries, fallback, sampling
and optional tracing. Before allowed traffic, verify that an invalid key
and a valid key without access to the working model both stop before
the provider. For every allowed request, verify exactly one upstream call
with the provider credential and no caller secret.

Within 60 s after load stops, join each gateway request ID to its provider
receipt, validated answer and exactly one persisted metadata record.
Require 100% coverage, exact per-key token totals, correct caller, model,
outcome and timing, and no message bodies in logs. Preserve Wyrd's
[capture boundary](../../../architecture/wyrd-security-posture.md#L77-L91)
and [authorized readback](../../../architecture/bifrost-design.md#L2643-L2650).
Disclose asynchronous writes, crash-loss exposure and mandatory extra work.
A correct response with a missing log fails parity.

### REQ-017 · Accept the comparison workflow on macOS

Before packet close, run [`--smoke`](design/gateway.md#macos-smoke) on
one macOS arm64 host using the same driver, fixtures, configurations,
provider and parity checks. Offer 5 requests/s for 2 s of warmup and
5 s of measurement per path and mode. Account for 10 warmup and 25
measured calls in each of the ten runs. A skipped product, failed control,
incorrect or missing call, failed parity check or unconfirmed cleanup
fails acceptance. Keep failures visible.

Regenerate both tables from saved records. Mark records and tables local
and unranked. Prove they cannot enter official comparisons or history.
This sample supports no percentile, throughput or efficiency claim.
Smoke can proceed independently of L2 removal.

### REQ-018 · Validate one common rate before ranking

Support a later [Linux pilot](design/gateway.md#linux-pilot-and-official-runs)
with rankings hidden. Use separate driver, gateway and provider hosts in
one zone. Each product shares 16 vCPUs and 32 GiB with all its required
services, including databases, caches and log collectors. Run unprofiled.

Start at 200 requests/s, independent of response time, with concurrency
headroom for roughly 236 simultaneous calls. Warm up for 10 s and measure
for 30 s per path and mode (6,000 measured calls at 200/s). Time the whole
pilot through reporting against an estimated 10 min on prepared hosts.
Check warmup stability and log backlog. Require spare driver and provider
capacity, zero missed arrivals and at least 99% of sends within 5 ms of
schedule. Correct driver or fixture failures before scoring.

If capacity alone prevents a common run, try half the rate for everyone
before freezing version 1. Record the pilot decision for publication.
Freeze the common method only after validation. Never retune per product.
Keep failed or unsupported entries visible and unranked with reasons.

### REQ-019 · Reproduce both tables and bound claims

Render [separate tables](design/gateway.md#what-the-website-shows) from
saved records. For qualified runs rank by mean time from scheduled send
to the complete buffered answer or first streamed content, less the
matching provider-only mean. Show client p50 and p99 alongside the control,
including stream completion. Never subtract percentiles. Verify the
ranking decision with controlled records and known timings. Show that
an otherwise eligible entry loses its rank for a missing or duplicate
log, failed parity or a missing or mismatched control. Smoke and pilot
records must remain unranked even when all checks pass.

Show errors, logging coverage, CPU and independently sortable peak resident
memory for the whole required stack, counting shared pages once. Provide
one run command, pinned versions and image digests, sanitized configurations,
hardware, exact messages, tokenizer, byte sizes, usage, raw measurements
and failures for reproduction. Separate changed methods, workloads or rates
onto different boards. Confirm close results with a fresh reversed-order
pass before declaring a winner. Report unresolved differences as
inconclusive. Results apply only to the tested load and resources and
cannot establish maximum throughput or long-term memory stability.
