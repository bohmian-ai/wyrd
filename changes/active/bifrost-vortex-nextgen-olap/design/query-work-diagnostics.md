# Query work diagnostics for Bifrost phases 3–5

Status: finalized. The maintainer accepted this extension to the existing
phase design and gates.

## Outcome

For an acceptance query or a ClickBench repetition, the maintainer can tell
which optimized work happened, which contributions used the ordinary path,
and what changed from a matched control. Correct results and observed work
are separate assertions. Work counts explain changes in work volume. CPU
samples and existing timing boundaries help investigate time. Operator times
sum across partitions and can overlap, so there is no additive accounting
of wall time or universal attribution for a latency delta.

## Ownership, capture and comparison

Oracle already owns [one profile per query](../../../../architecture/bifrost-design.md#admission-and-memory)
and folds DataFusion counts from executed operators, including applicable
remote stages. Add only the phase-specific work observations listed below.
Operators record work at the consumer that did it, after the operation
happens. Aggregate in existing per-operator or partition metrics and use the
existing remote fold and settled QueryProfile emission. Batched updates or
worker-local accumulation are private choices. A real remote test must
establish that new metrics survive the existing fold and are counted once.

Collect the new observations only in a scoped test capture or the existing
ClickBench CPU diagnostic invocation. Explicit diagnostic capture is the
enablement boundary. Installing the ordinary process metrics recorder already
enables QueryProfile and must not enable this new work counting. Capacity opts the server it
launches into capture for the CPU diagnostic invocation only. Managed remote
proof opts in each participating Oracle process at startup through the same
local launch configuration. The opt-in affects metric collection only and
does not travel in peer messages or change execution eligibility. A worker
without capture contributes unavailable evidence. Disabled
execution allocates no new counter state and incurs no per-unit update, lock,
clock or emission for these observations. Verify that boundary with the normal
recorder installed. Do not promise literal zero instruction cost.

Use the existing SDK trace context propagation to tag each diagnostic
invocation with a unique trace identity. Carry that identity at the leader's
settled profile emission so capacity can join the emitted record to its
`(query index, repetition)`, even when settlement follows response delivery.
Reuse the logging/capture owners and the existing diagnostic artifact
lifecycle. Extend the ClickBench run record writer and summary to save and
show a typed work record beside the existing profile artifacts. Read through
the owning tool. Keep the official result JSON unchanged. No new public SDK
or server surface, peer protocol, hot-path wait, production metric label
for trace/query identity, or per-row trace event. Sysadmin metric scraping is
not how the harness attributes work to a query.

For each repetition record the typed counts and status: complete, partial,
unavailable or not applicable. Zero means a completed observation of no work.
A missing remote contribution, failed fold, unobserved completion or unmatched
identity cannot become zero. Capture failures leave SQL results and terminal
behavior alone. Collect diagnostic evidence within the runner's existing
settlement/lifecycle boundary and do not block query delivery to obtain it.

At Gate 2B, use the existing five-file CPU diagnostic run for the candidate
and a matched diagnostic control for each causal comparison. Record exact
Wyrd/fork identities, input/selection, query variant, build settings and
run/cache state. Compare like query/repetition and counter units only. An
older control with no instrumentation has unavailable counts. It can
establish timing but cannot establish a work-count delta. A 100-file
diagnostic replay is optional when the 5-file run cannot exercise the
scale-sensitive behavior; document the question first and use the existing
runner. Gate 3 acceptance and official scores use uninstrumented qualifying
runs, with the new diagnostics inactive. Full-scale diagnostic results
never substitute for them. Log conclusions and limitations in the existing
experiment entry. Keep raw captures under the benchmark artifact policy.

## Required observations and proof

| Phase | Minimal observations | Discriminating proof |
|---|---|---|
| 3.2 prepared input | Prepared tiles consumed and generic decode of fallback spans. Keep units explicit. | On a fully eligible fixture assert prepared consumption and no generic decode of that fixture. Assert fallback on an intentionally unsupported input. At the Vortex owner test no heap allocation in the tile loop after admitted scratch setup. |
| 3.3–3.4 grouped strings and distinct | Selected dictionary-code rows, rows that need full-string handling, deferred value materializations, and selected rows processed by the fused distinct/rider consumer. | Real cross-slice identity and nullable rider fixtures assert correct state/output and actual code-domain or distinct work. Make declined shapes exercise ordinary execution. Add prefix scan counts only if needed to distinguish observed dictionary work. |
| 3.5–3.6 selection | Two-pass admission/decline with admitted keys and eliminated selected rows. Row Top-K payload rows actually gathered. | Eligible complete-domain fixture eliminates a known loser. Split-worker fixture declines, with exact global winner. Top-K fixture requires an ordered result and payload work only on admitted locators. |
| 4.1–4.2 reuse | Dictionary-expression cache hit, build and refusal. Predicate granules reused, evaluated, or answered by complete None/All coverage. | Scoped warm reuse consumes the intended entry without rebuilding it. Miss/refusal/cancelled-coverage fixtures show their actual path and exact answers. At the cache owner prove reuse of charged backing and charge retention until the last borrower releases it, including after eviction. |
| 4.3 aggregate evidence | Metadata-folded and scanned granule contributions for the asserted aggregate, plus AVG proof decline. | The mixed fixture observes both kinds on the same query, with exact typed state/result. A proven AVG folds and an unproven combined bound scans. A scan needed for one aggregate can coexist with a fold for another in the same granule. |
| 5 qualification | Physical object evidence scoped to Bifrost serving reads and publications, by case or shared fixture. | Applicable L1 writers publish Vortex objects and readers actually decode persisted Vortex objects. Link evidence to the exact final candidate. Identify live-only cases. Inventory all production persisted paths. ClickBench source files and reference verification may read Parquet. |

These are work witnesses for the existing acceptance cases, not extra
standalone gates. Use zero fallback only at the operation and input scope
proven fully eligible. Mixed plans must show both paths. An unrelated cache
charge changing is not a warm-hit failure. Use the existing targeted
schema/validity cases at their owner: applicable nullable/all-valid/null
and byte representations, slices and granules, refusal and lifecycle.
Do not multiply every fixture by data types its operator cannot accept.
A pointer can corroborate shared backing but does not prove ownership or
absence of other allocations.

Before feature production edits, pin the assertion and the meaningful RED
in the existing independently reviewed test-only milestone handoff. At
Gate 2B record the observed path and work alongside CPU diagnostics. The
pre-Gate-3 reviewer uses those counts and the correctness evidence to
explain any discrepancy; no fixed latency attribution threshold is added.
The first instrumented local and remote fixture must demonstrate exact work
counts, a single matched settled query record, and explicit missing-evidence
handling. The disabled-path test must show that an ordinary recorder does
not start this capture. Phase 5 reuses the accepted tests and proves the
physical storage boundary through the applicable L1 evidence.

## Handoff

The proposal reuses QueryProfile, DataFusion execution metrics, SDK trace
propagation, capacity and the existing benchmark owners. The main cost is
adding precise observations and testing the query-to-record join; in a
diagnostic run, collecting and emitting evidence can perturb timing.
The agreed scope is recorded in [spec revision 4](../spec.md) and the same
three phase tasks. Those artifacts are ready for review of their text. This
handoff records design agreement and performs no implementation or benchmark.
