---
id: TASK-002
kind: implementation
status: proposed
spec: SPEC-ci-compilation
spec_revision: 2
requirements: [REQ-002, REQ-003, REQ-006, REQ-007]
depends_on: [TASK-001]
---

# Bound production builds by affected consumers

After 001 supplies target-aware execution, a production edit must reach
each affected consumer without automatically preparing the entire family.
Prove the lightweight leaf first, then widen to shared production inputs.

## Ownership and limits

Extend Workspace.closure consumers in [select-ci.py](../../../../.github/scripts/select-ci.py)
and their [family runner](../../../../scripts/run-family-tests.sh), check
and capability lanes in [mise](../../../../mise.toml). Normal and build
edges propagate transitively. Direct dev edges add tests only. Keep
generated, binding, platform, service and packaging obligations.

The current test:wyrd starts Postgres, migrations and build:server before
package filtering. Resolve required setup before that cost. Add the missing
pure-package path at this consumer. Keep test:wyrd standalone complete.
Own scoped lint through nested check calls, including verify:bifrost.
Preserve its complete capability obligations. Leave explicit test routes
broad until 003 can consume this same wiring.
No test-only route redesign, fixture sharing or crate restructuring.

## Acceptance

1. **Local leaf · REQ-002/003/007.** Use the new scoped test:wyrd path for the
   [umbrella library](../../../../crates/wyrd/wyrd/src/lib.rs) input.
   Check its manifest and tests for prerequisites. Execute the selected
   package lint and ordinary nextest work through the production path.
   Observe the library and both public_surface and umbrella_integration
   targets with no unnecessary worker, SPA, browser,
   migrations or database starts. A library-only dev:test run would miss
   integration binaries. Compare setup and target counts to the prior lane.
2. **Local consumers · REQ-002/006.** In the shared selection lane compare
   a shared outbox edit against actual Cargo edges and explicit consumers.
   Retain verify:bifrost, test:wyrd, test:gateway:gate, docs:check and both image
   families. The gateway shard covers ignored cases only. Preserve the
   ordinary family obligations separately. Use item 4's invocation records
   to compare ordinary and ignored cases across retained lanes, especially outbox
   library tests in verify:bifrost and test:wyrd. Match case, target,
   resolved features and environment. Execute equivalent cases once in
   the combined selection, preserving standalone coverage. For each repeat
   beyond retries, identify the distinct obligation it proves.
   A dev-only CLI edge selects tests without adding images on its own.
   Preserve Oracle test-support where selected. Reuse existing
   dispatch tests and inspect the new effective commands for missed edges.
3. **Feature proof · REQ-002.** Verify affected all-target, all-feature
   Clippy and the separate shipped wyrd-server binary check when affected.
   Compare resolved features to required configurations. Confirm an
   incompatible owner edit fails in an unchanged consumer through the
   selected check. Keep ordinary test flags independent. Unknown feature
   coverage keeps workspace lint and leaves that route unresolved.
4. **Selected CI · REQ-002/006.** Use actual selected jobs for expensive
   consumer execution where equivalent. Reconcile outbox obligations with
   actual build, lint and case evidence for its selected consumers. A full
   run alone cannot establish scoped arguments. Fill only uncovered
   execution gaps through the affected owners. Integrated review owns the
   live production PR and cross-route comparison.

Apply the [shared charter](README.md#shared-charter) and [design](../design/notes.md).
Rust file and Clippy caps apply only to Rust edits. No product changes.
