---
id: TASK-014
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-017, REQ-018, REQ-019, REQ-021, REQ-023, REQ-024]
depends_on: [TASK-011, TASK-012]
---

# Optimize and qualify agent telemetry storage and retrieval

[Source and acceptance rules](../plan.md#source-and-acceptance) · [Approved contract](../spec.md) · [Design](../design/notes.md#deferred-performance-qualification)

**Held.** Requires G, internal journeys, a quiet released host and separate authorization. Participant and scoring agreement is a hard dependency of the external comparison. Never select competitors or weights during execution.

## From real captured sessions to two independent standings

Use 011's retrieval and 012's ranked discovery with
[the Exgentic protocol](../design/workloads.md#agreed-exgentic-benchmark-approach)
and [comparison audit](../research/agent-telemetry-benchmarks.md#self-hosted-comparison-audit).
Extend `crates/wyrd/wyrd-capacity/src/{experiment,capacity}.rs` and the
existing query and result readers. Use `wyrd-client` for public operations.
Reuse the query driver under `src/bin/capacity/query/run.rs`. Its
`telemetry.rs` generator cannot substitute for actual Exgentic shards.
Use `Bifrost::describe_table`, `bulk_load`, `trace_timeline`, `sql`
and 012 discovery with real OTLP export for online comparisons.
Add the missing workload runner through mise before runs. Record its
actual comparison commands and accepted adapter versions. No independent
agent benchmark lane exists on the starting base.

Use stage measurements to isolate excess probes, range overfetch,
decode work or retained bytes. Correct the responsible writer or reader
in 008/011 or ranking path in 012. Repeat affected fidelity, isolation
and fallback cases, then compare the revised commit on the same inputs.
Keep external scoring separate from internal optimization.

## Acceptance in order

1. **Establish fidelity (017–019, 021).** Verify a small server-described
   Arrow bulk round trip to spans before using all nine pinned shards
   once per load. A refusal blocks that comparison. Reconcile original
   identities, parent and incoming links, typed contents, tool results,
   missing fields and order. Run online OTLP separately on clean storage.
   Reconcile WAL acknowledgments, rejects, visibility and publication.
   No cloned sessions or dropped evidence. Verify actual covered lookups,
   scans, roles, rare and repeated hits and full terminal client records.
2. **Qualify Bifrost (021, 023, 024).** Compare ordinary Variant,
   experimental flat references and local prefix sharing before and after
   Forge. Never register the flat control for production. Break down
   compressed payloads, dictionary, references, postings, metadata and
   retained copies. Run waterfall, detail, full timeline, role-aware
   search and model/token groups on short, median and long traces at one
   and 64 clients. Report cold/warm p50/p95/p99, samples, range and
   decode work and result bytes by stage under REQ-024. Compare covered,
   mixed and forced exact on the same authorized capture. Require lower
   settled bytes, ≥80% published throughput, ≤110% append and existing
   retrieval p99 per operation, lower warm search p99 with parity, no
   lost accepted spans or persistent debt growth.
3. **Compare independent systems (021, 024).** Before timing, obtain the
   agreed participant list and scoring method. Freeze hardware, adapters,
   common OTLP capture, durability, matched sustainable offered load,
   retrieval semantics and completeness checks. Reconcile outputs before
   comparing terminal latency. Report per-workload cache and concurrency
   results. Rank settled bytes and retrieval separately. Missing comparable
   evidence, summaries substituted for full payloads or internal results
   alone cannot support leadership. Both wins are required for a combined
   claim.

## Verification

New comparison TDD `NOT_APPLICABLE`. Use the capacity owner tests and actual SDK/OTLP/Oracle journeys as correctness controls. Follow the [benchmark hold](../plan.md#benchmark-hold). Preserve raw records, revisions and failures with the run.
