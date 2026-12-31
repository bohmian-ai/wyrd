# Gateway workloads and public comparison

The [combined design](notes.md) covers both
[Gateway L1](#gateway-l1) and the [public leaderboard](#public-gateway-leaderboard).
Use L1 for development, the macOS smoke for functional acceptance and
the Linux comparison for official measurements.
The timings below are budgets to validate.

## Gateway L1

A Gateway contributor should be able to locate a regression in handling a
small request, relaying a stream, moving larger messages or recording payloads.
No live provider or SDK is required. These cases cannot establish production
model latency, multi-tenant fairness, overload recovery or maximum capacity.

### What each comparison tells us

The [approved L1 protocol](../../../completed/2026/l1-benchmark-protocol.md)
ships [five routine cases and three targeted controls](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/cases.tsv#L21-L28).
Each authenticated caller sends HTTP chat completions over a reused connection
through the real server to an immediate local upstream. Each caller validates
the answer before issuing another request. The [fixture](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/mod.rs)
uses distinct credentials for concurrent callers. A client count fixes
concurrency, so completed requests/s can differ between cases.

| Routine case | What changes and what to read |
|---|---|
| `buffered-1kib-capture-metadata.c1` | One caller, 1 KiB each way. Establish the warm, lightly loaded cost of authentication, authorization, routing, admission, translation, accounting and response handoff. |
| `buffered-1kib-capture-metadata.c64` | Same request with 64 clients. Compare completed requests/s, CPU/request and added p99 with c1. Rising queue delay points to contention. These two points alone cannot locate saturation. |
| `streamed-1kib-capture-metadata.c64` | A 1 KiB request returns 32 data events. Check handoff of the stream head, the first complete event at the client, and the final frame separately. This catches a fast start masking slow relay. The upstream sends a burst with no token delay. The response shape differs from buffered, so the delta includes framing and content differences. |
| `buffered-64kib-capture-metadata.c64` | Grow both request and response to 64 KiB, keeping metadata capture and concurrency. Compare with the small buffered case for size sensitivity. This cannot separate upload from download cost. |
| `buffered-64kib-capture-payload.c64` | Same large exchange with request and response payload capture. Compare only with the large metadata control. Check capture bytes, CPU/request, RSS, throughput and drain alongside latency. Capture staging continues after handoff. |

Keep the three existing c1 variants for streaming and large metadata/payload
as targeted controls. Run one to see whether a c64 problem also occurs without
competing clients. Full repeats the five routine cases. No additional soak
case currently answers a distinct qualification question.

For each successful call compute server elapsed to handoff minus the union of
that call's provider waits, then calculate p99. For streams report both handoffs.
Keep client elapsed separately. Never subtract percentiles. Preserve the
[phase breakdown](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/mod.rs#L466),
including queue delay overlapping admission, stream relay, capture after
handoff, provider time, residual and Scribe outbox writes. A fast response
can coexist with a growing write backlog.

### Fast iteration and Full evidence

Use the [shared registry, clocks, build and comparison rules](notes.md#one-registry-two-clocks).
Only complete, clean, VALID, unprofiled Full sweeps are eligible for
Gateway history. A Gateway sweep requires no Verification queue reference.
Use `mise run benchmark:l1:gateway` with the same `--cases`, `--soak`,
`--list-cases` and profiling semantics. Keep Gateway's `--pace` diagnostic.
No SDK builds. Default to Fast with 10 s warmup and three 10 s windows.
Use `--soak` for Full with 30 s warmup and three 30 s windows.
Five cases budget 3 min 20 s and 10 min
respectively before setup, drain, capture, cleanup and reporting. Validate
sample floors and stability independently of Verification. Keep both clocks
on identical fixtures, optimized builds, resources and integrity checks.

Reuse the built binaries and immutable fixture inputs. Each case writes
captures, so keep independent server, PostgreSQL, WAL, clients, counters
and storage until setup reuse passes the same isolation proof as Verification.
Keep warmup and late work out of throughput. Reconcile arrivals, validated
answers, timing counts and staged captures through drain. A dropped, shed,
lost or missing capture, a malformed stream, unaccounted requests or a
drain timeout invalidates the case. Aggregate counts alone cannot establish
per-request payload identity.

## Public Gateway leaderboard

Compare Wyrd, LiteLLM Proxy, Maxim Bifrost and Kong AI Gateway on the same
document questions. Give website readers separate buffered and streaming
results they can reproduce. Follow
[ClickBench](https://github.com/ClickHouse/ClickBench) in publishing a fixed
workload, runnable configurations and raw results. Validate the agreed
starting settings in a pilot before freezing version 1.

Both leaderboard modes run independently of daily L1. Use synthetic callers and documents
and one deterministic simulated provider. Keep normal product authorization,
accounting and audit enabled. No live tenant, billable model traffic or
real provider secret is needed. Use one request ID to join the scheduled
call, provider receipt, validated response and persisted metadata.

### One document question, two ways to receive the answer

Replay a fixed set of synthetic document questions. Target 8,000 input
tokens across system instructions (500), chat history (1,500), retrieved
passages (5,500) and the question (500). Return the same 300-token answer
in both modes for each question. Publish the exact messages, tokenizer,
byte sizes and usage. This is a context-heavy example.
[OpenRouter's workload study](https://openrouter.ai/assets/State-of-AI.pdf#page=15)
shows wide variation by use case. Keep the small 1 KiB control in L1.

| Mode | Same simulated provider and answer | What a caller experiences |
|---|---|---|
| Buffered | Return one JSON response at 1.18 s. | How long a backend waits for a complete result it can use. |
| Streaming | Flush the first content at 200 ms, then 49 more chunks 20 ms apart. Finish with usage and `[DONE]`. | How soon a chat user sees text and whether the gateway delays the rest. |

### macOS smoke

The implementation must pass `mise run benchmark:gateway:leaderboard -- --smoke`
on macOS arm64. Use the same driver, document fixtures, provider behavior,
gateway configurations, authorization and [log checks](#equal-work-is-required-to-rank)
as Linux. Run on one Mac with one gateway stack at a time, including its
required services. Drain and reconcile between buffered and streaming
traffic. Tear down each stack before starting the next.

Run all four gateways and the provider-only control in both modes. Each
of the ten runs offers **5 requests/s** for **2 s of warmup** and **5 s
of measurement**. Account separately for 10 warmup and 25 measured calls
per run. Budget **70 s of scheduled traffic** overall. Startup, denial
checks, drain, log reconciliation, teardown and reporting take extra time.

Check invalid and unauthorized keys before sending allowed traffic.
Validate every answer, stream ending, upstream call and usage total.
Require one persisted metadata record per successful gateway request.
Missing logs, a failed control, a skipped product or unconfirmed cleanup
fail the smoke. Keep failures visible in the report.

Mark the records and both regenerated tables as local and unranked.
Verify they cannot enter official comparisons or release history.
This small sample proves the workflow only. It cannot support percentile,
throughput or resource-efficiency claims.

### Linux pilot and official runs

Use `mise run benchmark:gateway:leaderboard` on the prepared Linux hosts.
Start at **200 requests/s per mode**, one mode at a time. Replay the same
prompt and caller sequence over reused connections at a [fixed rate](https://grafana.com/docs/k6/latest/using-k6/scenarios/concepts/open-vs-closed/).
Allow for roughly 236 simultaneous requests plus headroom. A 64-request
cap would prevent the driver from reaching this rate.

Each gateway and a [provider-only control](https://docs.litellm.ai/blog/sub-millisecond-proxy-overhead)
run both modes. Warm up for 10 s, then measure for 30 s (6,000 requests
at 200/s). Track warmup calls separately and drain all outstanding calls.
Five paths × two modes × 40 s gives **6 min 40 s of scheduled traffic**.
Target under 10 min on prepared hosts, including setup, drain, log checks,
cleanup and reporting. Time the whole pilot. The end-to-end budget is an
estimate. Check for stable warmup and logging backlog before accepting it.

Start each stack once. Drain and reconcile between modes, isolate their
records and report memory carried into the second mode. Use separate
driver, gateway and provider hosts in one zone. Each gateway shares its
16 vCPUs and 32 GiB with all required databases, caches and log services.
Run one product at a time without profiling.

### Equal work is required to rank

| Self-hosted gateway | How to configure the same work |
|---|---|
| Wyrd | Give each principal a [scoped invoke grant](../../../../crates/wyrd-spec/src/auth/permission.rs#L1077). Read back [Gateway calls](../../../../architecture/bifrost-design.md#L2646) after Scribe drains. |
| LiteLLM Proxy | Restrict [virtual keys](https://docs.litellm.ai/docs/proxy/virtual_keys) to the model. Keep [database spend logs](https://docs.litellm.ai/docs/proxy/ui_spend_log_settings) enabled with content storage off. |
| Maxim Bifrost | Require [virtual keys](https://docs.getbifrost.ai/features/governance/virtual-keys) with a model allowlist. Enable the log store and disable [content logging](https://docs.getbifrost.ai/features/observability/content-logging). |
| Kong AI Gateway | Use [Key Auth](https://developer.konghq.com/plugins/key-auth/) and [ACL](https://developer.konghq.com/plugins/acl/) on a fixed-model [AI Proxy](https://developer.konghq.com/plugins/ai-proxy/) route. Enable [usage statistics](https://developer.konghq.com/plugins/ai-proxy/reference/) without payloads through [HTTP Log](https://developer.konghq.com/plugins/http-log/) to a local persistent collector. Count the collector. |

The [current Wyrd fixture](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/workload.rs#L38-L102)
grants every model and uses no upstream credential. For the leaderboard,
reject an invalid key and a valid key without access to a working model
before either reaches the provider. Verify one authorized upstream call
per request with the provider credential and no caller secret. Disable
response caching, retries, fallback, sampling and optional tracing.

Require every scheduled call to complete correctly, including the full
answer, finish and usage. For each gateway, require **100% log coverage**.
Within 60 s after load stops, reconcile every
request ID with one persisted metadata record and exact per-key token
totals. Verify caller, model, outcome, timing and absence of message bodies.
Disclose asynchronous writes, crash-loss risks and any extra mandatory work.

For the Linux pilot, run all four and the direct control with rankings hidden. Require at least
99% of sends within 5 ms of schedule, no missed arrivals and spare driver
and provider capacity. Fix driver or fixture failures before scoring.
If capacity alone prevents a common run, try half the rate for everyone
before freezing v1. Publish the pilot decision. After freezing, list failures
and unsupported features as unranked with reasons. Never retune per entry.

### What the website shows

Publish two tables. Rank buffered responses by average added time to the
complete answer and streams by average added time to first content.
Measure from scheduled send and subtract the matching provider-only mean
from the gateway mean. Show client p50 and p99 beside the control,
including streaming completion. Never subtract p99s.

Both tables show CPU usage, percentage of calls logged and an independently
sortable memory column. Report errors and the reason for each unranked entry.

For official Linux runs report **peak sampled stack PSS (MiB)**. Under the
[benchmark exception](../../../../AGENTS.md#L77-L84), read each required
process's [proportional set size](https://docs.kernel.org/filesystems/proc.html)
from `/proc/<pid>/smaps_rollup`. Sum the readings at each sample and keep
the highest complete total in each mode's measured window. Pages shared
only within the stack count once. Pages shared outside it contribute the
stack's proportional share. Record the sampling interval and check its
cost during the pilot. Shorter peaks can go unobserved. The macOS smoke
leaves this official measurement unavailable.

One pass cannot establish repeatability. Confirm close results with a
fresh pass in reversed order before claiming a winner. Report unresolved
differences as inconclusive. Limit claims to this traffic rate and workload.
This run cannot establish maximum throughput or long-term memory stability.

Publish a single run command, pinned versions and image digests, sanitized
configs, hardware, raw measurements and failures. Render the table from those
records. Version the method and keep changed workloads or rates on separate
boards. These runs stay outside L1 history.

## Preserve L1 diagnostics before removing L2

The [paced L1 driver](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/run.rs#L883)
imports `Schedule`, `Driven`, `MISS_AFTER` and `open_loop` from Gateway's
L2 module. Retain their dependencies, including `Planned`, and scheduler
tests under the surviving owner before deleting the four-tenant workload.
Verification imports Gateway wait metrics and Bifrost UI fixtures use
Gateway callers. Exercise both consumers after removal. Verify paced arrivals at fixed requests/s,
the in-flight bound, late and unsent accounting and post-drain memory by owner.
For example, pace both 64 KiB cases equally when comparing allocation
pressure. A closed-loop test may send fewer requests on the slower path.

Preserve the [shared diagnostic checks](notes.md#diagnostics-for-verification-and-gateway).
The first useful result is a selectable Fast metadata/payload pair with
saved, reproducible reports. Repeat through the Full clock and verify
cross-clock rejection. A CPU or heap request must produce readable role-specific
captures or explicitly report incomplete profiling. Exercise operator-selected
pace with profiling and verify neither run can enter qualifying history.
Keep Gateway L1 status independent of the retired 500 µs objective.

## L1 validation requirements

- Give each headline p99 its own per-window 1,000-sample check, including
  c1 and both stream handoffs. The [current declarations](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/gateway/mod.rs#L325)
  attach percentile checks to c64 objectives. Preserve sample validity
  independently of any performance threshold.
- Mark paced cases and sweeps diagnostic in the saved record and rendered
  table. [History already refuses them](../../../../crates/wyrd/wyrd-capacity/src/bin/capacity/sweep.rs#L289).
  Preserve the scheduler's sent-arrival lateness distribution as well as
  missed and capped counts. Exercise the existing 5 ms p99 start-lateness
  rule. A single pace applies to every selected case. Pick cases that can
  sustain it, especially when c1 has only one open slot.
- Check peak backlog and drain during Fast validation. A short payload
  window may end before storage pressure builds. Full must still exercise
  the sustained workload. Never infer per-request allocations from cumulative
  heap totals divided by measured calls alone. Match the whole captured
  workload, including warmup, or report totals with their scope.

Benchmark execution and publication require separate authorization.
