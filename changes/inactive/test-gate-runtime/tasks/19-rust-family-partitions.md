---
id: TASK-019
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-03, REQ-12, REQ-13, REQ-18]
depends_on: [TASK-001, TASK-003, TASK-004, TASK-018]
---

# Distribute family packages across existing CI workers

Use TASK-001's Oracle feature handling, TASK-003's selected packages and environments, TASK-004's compatible checkout prerequisites and TASK-018's actual job and case evidence. Follow [the assignment design](../../../initiatives/test-gate-runtime/research/workflow.md#distributing-rust-family-tests). Extend `gate_shards`, `plan_jobs`, `gate_jobs` and `ci_jobs` in `.github/scripts/select-ci.py` and the PR and nightly consumers. Preserve `mise.toml` local family commands and `scripts/run-family-tests.sh` discovery. Replace assumptions about a fixed worker layout in selector tests and [the CI guide](../../../../TESTING.md#what-ci-selects).

## Acceptance

1. **CI plans a full PR and a nightly run (REQ-03, REQ-13, REQ-18).** Build the assignment from workspace membership and compatible features and services. Use available timing evidence to distribute groups across existing workers. Include packages with no timing history. Compare the full PR and nightly assignments, each worker's actual package arguments and execution with independent expected membership. Detect a dropped or repeated case, including feature-gated Oracle cases. Keep local family behavior, platform and image jobs and isolated nightly Postgres checks. Maintain serial Cargo steps per checkout and one writer per compatible cache key and backend.
2. **A scoped PR selects part of that assignment (REQ-12, REQ-18).** Exercise a single package, a cross-family consumer and a worker with no applicable packages. Intersect each worker with actual selected packages. Omit empty intersections before invoking a runner where an empty filter means all. Check actual execution and the earlier SDK and MCP ownership. Full selection remains complete even with no scoped filter.
3. **A required partition fails to report (REQ-18).** Exercise the matrix and `.github/scripts/verify-required-jobs.sh` through the workflow's required result. Compare expected partitions with those actually reported. A missing, failed or cancelled required partition must prevent success while an intentionally unselected one may skip. A green result from the surviving workers alone is insufficient. Compare last finish, extra compilation, queues, setup and runner-minutes in both workflow types. Rebalance inside the current allocation.

Extend `mise run check:ci-selection` through its existing shell tests. Check actual matrix output, local and worker family commands, cache behavior and required-job summaries. Keep the installed CLI spending decision in TASK-020.
