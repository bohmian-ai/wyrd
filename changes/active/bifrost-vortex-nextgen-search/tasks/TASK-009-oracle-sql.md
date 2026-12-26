---
id: TASK-009
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-012, REQ-013, REQ-015, REQ-016, REQ-022]
depends_on: [TASK-001, TASK-006, TASK-007]
---

# E2 — Execute parameterized text SQL on one authorized view

[Source and acceptance rules](../plan.md#source-and-acceptance) · [Approved contract](../spec.md) · [Design](../design/notes.md#production-work-after-handoff)

**Deferred until [G](../plan.md#phase-2--integration-prerequisite-g).** Use the [integration rules](../plan.md#integration-proof) on the pinned merged base. No production edits before independent acceptance. Benchmark hold applies.

## From a bound query to a complete stream

TASK-001 supplies matching, 006 readable postings and 007 field statistics.
Start with the exact path on existing logs and custom data. Coordinate
with 008 for published index activation. Neither task needs the other's
completed verdict to start. Follow REQ-016 in this order.

Run case 1, then the filter and position checks of case 3 with 008.
Prove indexed and forced-exact parity before starting distributed
scoring in case 2. Preserve this first working indexed log revision.
After case 2, repeat case 3 including scores and close both tasks on
the same integrated commit. Keep the first control for 013 even if
the final scored revision differs.

Use [SQL semantics](../design/engine.md#query-contract-for-specification)
and [tokenization](../design/tokenization.md). Trace
`Bifrost::sql` through the server query service, Oracle's
`oracle/session.rs::OracleSessionTemplate`, `bindings.rs`, `planner.rs`,
`memtable_source.rs`, `vortex_scan.rs`, `codec.rs` and follower
execution. Rebind cached templates to the current authorized view.
Register and bind the approved functions once per expression in existing
session machinery. Feed exact file-local selections to the surviving
workers before condition reuse. Incomplete coverage is unknown. Include
field and analyzer semantics where reusing state. Do not depend on the
retired engine. Use Oracle admission, exchange and terminal ownership,
including for hidden rows, live capture, payload reads and cleanup.

## Acceptance in order

1. **Count actual matches (001–004, 015, 016, 022).** Through each SQL
   surface submit the same phrase on OTLP body_text and a bulk custom
   column. Include non-string log body, null, tokenless and duplicated
   inputs. Verify independent answers for every REQ-003 operation with
   bound scalars and list members, distinct minima, ordered gaps,
   split-token conjunctions, negated nulls and the Unicode pairs in
   REQ-002. Put the final eligible term beyond a constrained expansion
   buffer. Require exact fallback within budget or an explicit failure,
   never a truncated successful result. Reject bad
   patterns, tokenless operands, distances, gaps and minima before scan.
   Recheck existing SQL LIKE, ILIKE, regex and NULL behavior. Capture
   actual worker activation, cold planning, warm rebinding and invalidation.
   Deny mixed unauthorized requests before source dispatch. With restricted
   credentials warm state cannot leak counts or consume hidden statistics.
2. **Score on the complete population (004–006, 012, 015).** Use 007
   through actual exchanges with skewed partitions. Check ln(1.6), filter
   invariance, positive Boolean branches, negative-only, mixed-field and unrelated Boolean rejection, strongest
   expansion, overlap and explicit ordering against independent calculations.
   Assert NULL scores where required, no implicit sort, one evaluation for
   equivalent uses and no score exchange on filters. Compare single and
   multiworker runs. Interrupt a follower, revoke access during delivery
   and verify failed terminal, released capture and no later rows.
3. **Replace scans safely (002, 006, 012, 013, 015, 016).** With 008,
   mix live, hot, prior editions, compatible and uncovered files, overlapping
   sorted parts and deletes. Repeat before and after Forge and compare
   exact rows, positions and scores with forced scans on the same capture.
   Attribute every range once. Covered counts and eligible groups must
   perform positive posting, position or key work without body decoding.
   Force exact reads as the bypass control. Run the full resource and wait
   probes in the integration rules on real workers, including exhaustion
   during pattern expansion.

## Verification

Use the [integration proof and runner map](../plan.md#integration-proof). Record verified selectors, controls and revisions on the cases. Oracle distributed, prepared-scalar and analytical lifecycle journeys, OTLP logs and SQL clients. New expressions and indexed execution have TDD `NOT_APPLICABLE`. Preserve ordinary SQL and peer terminal behavior on G.
