---
id: TASK-010
kind: implementation
status: proposed
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-003]
depends_on: [TASK-002]
---

# Make collected cases and outcomes visible before recovery sign-off

Use the run and job identifiers from [TASK-002](TASK-002-runtime-and-cost.md)
on the first PR that includes case reporting. Reuse earlier reports only
where they already contain the required identities.
Start with the [Python integration lane](../../../../mise.toml#L1689), where
quiet pytest output can hide a case substitution behind identical totals.
Connect native runner results to the existing [PR](../../../../.github/workflows/lints-test.yml#L130)
and [nightly](../../../../.github/workflows/nightly.yml) evidence. Fill only
missing case detail. TASK-002 owns timing and totals. Preserve selection,
failure propagation and runner limits. Estimate 150–350 handwritten lines.

## Acceptance

1. **Trace one real selection (REQ-003).** For `mise run py:test:integration`
   on a recovered PR worker, follow selected pytest identities through
   execution to the retained job evidence. A reviewer must be able to
   distinguish collected cases, passes, failures, skips and cases never
   reached, including parametrized variants. Tie results to the tested SHA,
   job, environment and attempt. A failing test still fails the lane.
2. **Check the other consumers (REQ-003).** Inspect [gate shards](../../../../mise.toml#L2320),
   SDK platform jobs and the [standalone UI job](../../../../.github/workflows/lints-test.yml#L282)
   for the same evidence by surface, package, target and case. On a full PR,
   compare the expected [Vitest cases](../../../../crates/wyrd/wyrd-server/wyrd-ui/vitest.config.ts#L10)
   with collection and outcomes from [`mise run ui:check`](../../../../mise.toml#L1823).
   Track these cases separately from the Chromium integration journeys.
   Reuse existing Rust, Python, TypeScript and browser results where
   complete. Check each distinct reporting path once, including multiple
   invocations on one worker. Preserve earlier results when a later command
   fails or retries. Verify nightly uses the same reporting where it runs
   these lanes. Leave live nightly proof to TASK-009.
3. **Demonstrate the comparison (REQ-003).** Use [lane ownership](../../../../TESTING.md#which-lane-do-i-run),
   required journeys and prior case identities independently of the
   selector. Identify the pre-repair base SHA and use its retained results
   where available. The [failed main run](https://github.com/bohmian-ai/wyrd/actions/runs/51460394497)
   provides no results for suites blocked at installation. Where prior
   records are missing, use the base revision's test sources and focused
   runner collection to resolve generated or parametrized cases. Record
   reviewed changes since that revision. Source counts cannot prove execution.
   Show with recorded or representative results that an equal-count
   substitution, a required skip and a missing environment remain visible
   under a green summary. Retain expected identities by environment,
   including the standalone UI suite, or reproducible references to them.
   Give TASK-009 that baseline, reviewed changes, report locations and a
   worked PR comparison. Mark unresolved identities unverified.
   No new selection policy, aggregate gate or duplicate suite run.
