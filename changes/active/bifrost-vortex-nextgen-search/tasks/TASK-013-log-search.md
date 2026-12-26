---
id: TASK-013
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-001, REQ-003, REQ-004, REQ-005, REQ-006, REQ-012, REQ-013, REQ-014, REQ-016, REQ-020, REQ-023]
depends_on: [TASK-008, TASK-009]
---

# L2 — Optimize log search and qualify OLAP and SearchBench

[Source and acceptance rules](../plan.md#source-and-acceptance) · [Approved contract](../spec.md) · [Design](../design/notes.md#one-engine-for-several-consumers)

**Deferred until [G](../plan.md#phase-2--integration-prerequisite-g).** Use the [integration rules](../plan.md#integration-proof) on the pinned merged base. No production edits before independent acceptance. Benchmark hold applies.

Cases 1–2 are untimed after both 004 cases and 012 cases 1–2.
Keep the [benchmark hold](../plan.md#benchmark-hold) on cases 3–5.
After release and explicit authorization, schedule case 3 at the first
joint 008/009 predicate parity checkpoint independently of cases 1–2. Case 4 requires
012 cases 1–2 and the first 011 physical reuse revision. Case 5 requires
the verified adapter from cases 1–2. Preserve controls as they land.
Follow the [milestone decisions](../design/notes.md#benchmark-milestones).

## From a reviewed operand map to terminal SQL answers

Consume the pinned `benchmarks/searchbench/queries.json` and labels from
004 and the engine from 012 cases 1–2. Follow [the workload interpretation](../design/workloads.md#how-to-compete-across-the-workload).
Place the adapter with the existing `crates/wyrd/wyrd-capacity/src/bin/capacity`
query and ClickBench consumers. Reuse the real client, server-described
log schema from `tables/logs/records.rs`, bulk path and parameter binding.
The harness translates typed operations, projections and comparison rules.
No query-ID dispatch, alternate evaluator or precomputed result in the
server. Keep raw times at UTC nanoseconds. Reject lossy conversions.
Use small independently labeled rows for functional verification.
In 009's Oracle scan and aggregation paths, reuse the shared selection
for filtering and grouping. Fetch projected bodies only for surviving
rows where the query permits. Preserve exact fallback and SQL semantics.

## From preserved controls to comparable evidence

Use
[the capacity rules](../../../../benchmarks/AGENTS.md) and
[qualification design](../design/engine.md#agreed-performance-qualification).
Use existing ClickBench and capacity owners in
`crates/wyrd/wyrd-capacity/src/bin/capacity/` in `clickbench.rs`,
`query/{logs,run}.rs` and `summary.rs`. Expose missing SearchBench operations through
the repository capacity/mise owner and record actual supported commands
before timing. No such SearchBench timing task exists on the starting base.

## Acceptance in order

1. **Count and rank (001, 003–006, 020).** Load log rows through
   `Bifrost::bulk_load`. Use ordinary `Bifrost::sql` for every pinned
   operation in Q01–53. Verify labels, ordered Q13 gaps and reversal,
   Q24 split tokens and distance boundary, inclusive endpoints and
   one nanosecond outside. Preserve the adapter discrepancy report.
   Check tied top-100 membership and explicit score order with
   structured filters. Count actual SQL executions through terminal
   delivery. Compare with source labels independently of the adapter.
2. **Group, retrieve and correlate (003–006, 012, 013, 020).** Execute
   Q54–92. Check severity/scope groups, ordered and unordered minute
   boundaries, latest versus any 100 with multiplicity, Q73/Q81 zero
   lexical work and distinct valid nonempty trace IDs with duplicate
   service witnesses on another partition. Observe worker-local grouping,
   late payload gathering and covered body-free counts with positive
   controls. Reject skipped IDs, wrong projection or cutoff, precision
   loss, timeout and incomplete streams. Confirm 92 terminal answers.
   Do not infer a rank from these fixtures.
3. **Protect OLAP (016, 023).** Apply the [milestone protocol](../plan.md#benchmark-hold)
   once at the first joint 008/009 checkpoint. After review, compare
   `mise run benchmark:bifrost:clickbench -- --files 15 --runs 3 --verify`
   across matched clean commits. Compare every answer and query delta,
   load time, throughput and total bytes. For full qualification use
   `mise run benchmark:bifrost:clickbench -- --files 100 --runs 3 --verify`
   separately on G and disabled candidate. Require all 43 verified answers
   and all five [OLAP final bounds](../../bifrost-vortex-nextgen-olap/spec.md)
   on both, plus zero durable load-time and storage growth. Inspect
   result.json and summary.md. A 3% diagnostic trigger grants no allowance.
4. **Measure search cost and benefit (014, 023).** After 012 cases 1–2 freeze
   contiguous 1M diagnostic and 100M qualification inputs. Compare the
   first joint 008/009 predicate parity control (no production span layouts selected)
   with the first revision reusing those physical operations for span
   content or identifiers in 011. Pin both distinct SHAs as they
   land. Repeat affected comparisons on the integrated candidate.
   The pre-OLAP 006 buffer test and reader registration alone do not
   exercise this change. Compare log writes at equivalent coverage
   with no added write time or bytes and no throughput loss. Separately
   compare fresh indexed to unindexed through publication. Check ≥80%
   throughput, ≤2× total bytes and every field's coverage. On the same
   capture require ≤1/5 median warm latency for both selective counts
   and lower cold latency versus forced exact. Report mixed fallback
   separately. Run the complete REQ-014 query mix and matched competing
   traffic. Reconcile accepted writes and recovery debt, and both p99
   limits. Missing coverage, uncertain timing or hidden work cannot pass.
5. **Rank the log workload (020, 023).** With the verified adapter use the supplied
   billion rows, pinned queries and [upstream methodology](../design/workloads.md#searchbench-success-criteria).
   Check every terminal answer in both modes. Reconcile manifests,
   differences in Q13/Q24, ties, load time and storage. Reject a missing
   query or incomplete result. Use the contemporaneous scorer separately
   for hot and cold. Distinguish a valid lower rank from a first-place win.

## Verification

Use the [integration proof and runner map](../plan.md#integration-proof). Record verified selectors, controls and revisions on the cases. New mapping-to-SQL path has TDD `NOT_APPLICABLE`. Extend Oracle journeys with real Postgres and capacity adapter unit coverage. Rerun 004's exact comparator and 009 coverage. No workload timing or corpus load while held.

Existing comparison is evidence work. New adapter support has TDD `NOT_APPLICABLE`. Check capacity consumer tests, affected Rust lanes and artifact integrity. Preserve records and limitations for each comparison. No command above is authorized by planning.
