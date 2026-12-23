---
id: TASK-020
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-01, REQ-02, REQ-03, REQ-04, REQ-14, REQ-15, REQ-18]
depends_on: [TASK-005, TASK-007, TASK-008, TASK-009, TASK-010, TASK-011, TASK-012, TASK-013, TASK-014, TASK-015, TASK-016, TASK-017, TASK-019]
---

# Finish the integrated gate within the agreed hour

Use the delivered journeys, fixtures and reviewed case mappings from TASK-005 and TASK-007 through TASK-017, including their predecessor retirements. TASK-019 supplies the planned and executed partitions, corrected selection, checkout setup and summaries from its predecessors. Follow [the timing model](../../../initiatives/test-gate-runtime/research/workflow.md#proof-of-an-hour). Optimize the actual last finish through existing task owners. This is the integrated candidate's performance proof. Reuse it at change review for the same candidate.

## Acceptance

1. **Maintainer reconciles the delivered suite (REQ-03, REQ-04, REQ-15).** Recount the working sources using the original 10,387-declaration [inventory rules](../../../initiatives/test-gate-runtime/research/workflow.md#what-was-scanned). Include all new tests. Report the net count against 1,039–2,077 fewer, explain retained cases and any shortfall. Check each accepted consolidation family has evidence of a failing labeled assertion for a plausible wrong result. Compare reviewed replacements with independently expected and actually executed cases, including all 57 ordinary Oracle declarations or replacements. Show distinct runner cases, repeat executions, setup and boot reductions separately. Missing required evidence invalidates a run regardless of time.
2. **Developer runs the warm local gate (REQ-01, REQ-03).** Identify the ordinary source edit for each attempt and retain ordinary dependency and compiler caches. Time `mise run -c gate` from invocation to exit, with rebuilds, services and cleanup inside the clock. Preserve all failure reports. If needed, use the [local execution model](../../../initiatives/test-gate-runtime/research/workflow.md#proposed-execution-model) to overlap only already-built work proven independent of writers, Cargo, ports, homes and service projects. Verify teardown and resource limits. Record three consecutive complete successes each strictly below 3,600 seconds. Report cold observations separately without requiring a baseline.
3. **Maintainer evaluates full workflows (REQ-02, REQ-03, REQ-18).** Use real full PR and nightly workflow records, including their distinct required jobs. From creation to the last required completion count queues, cold misses, setup, image chains, checks and cleanup. Preserve nightly-only verification. Report the two types separately in one CI sequence of three consecutive complete successes, each strictly below 3,600 seconds. Keep this sequence independent of local results. Report maximum time and total runner-minutes. A miss, failure, cancellation or missing proof breaks the affected sequence. Scoped runs and isolated worker times cannot substitute.
4. **Maintainer addresses a deadline miss (REQ-14).** During the preceding runs use post-change timestamps to identify the blocking work. Optimize existing workers first. Only if the combined TS and Rust journey worker still prevents meeting the deadline may one additional installed CLI worker take its real binary preparation and fresh-install journeys. Compare the later finish of the resulting workers, including queues, cache restores and repeated builds. Preserve full and scoped coverage, nightly parity and required-result aggregation. If another job such as Rocky determines completion, work on its actual waits within the existing budget. Preserve bundle and image identity. Recheck `mise run check:ci-selection` after matrix changes and establish the required sequences on the resulting candidate. No additional spending, relaxed timeouts or omitted checks.

Keep unavailable external workflow evidence explicitly open. A local simulation or an estimated speedup cannot complete the CI scenario.
