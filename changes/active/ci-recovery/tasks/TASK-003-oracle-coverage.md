---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-ci-recovery
spec_revision: 2
requirements: [REQ-003]
depends_on: [TASK-001]
---

# Restore ordinary Oracle integration coverage

Use the working Rust setup from TASK-001. The [integration target](../../../../crates/vala/bifrost-oracle/Cargo.toml#L17)
requires `test-support`, while the dedicated gate selects ignored cases.
Restore ordinary coverage in the [family runner](../../../../scripts/run-family-tests.sh)
without widening other families or adding a second suite. See the
[coverage design](../design/notes.md#prove-coverage-and-measure-cost).
Estimate 40–160 handwritten lines.

## Acceptance

1. **Select the target (REQ-003).** Compare full `mise run test:vala`
   and a scoped Vala selection containing Oracle with a selection that
   omits it. Oracle members get `bifrost-oracle/test-support`. Unselected
   packages stay out. A requested family matching no package fails.
2. **Reconcile real executions (REQ-003).** The [source audit](../../../initiatives/test-gate-runtime/research/bifrost.md#establish-what-runs-first)
   counted declarations. Identify the 57 ordinary cases from source and
   account for any reviewed replacements. Compare nextest collection with actual case
   results in the migrated Vala lane and `mise run test:bifrost:gate`.
   Each intended case runs once per required environment, ordinary in
   Vala and ignored in the dedicated gate. Counts alone miss substitutions.
3. **Preserve standalone use (REQ-003).** Verify both groups still execute
   through the existing standalone Bifrost path. Credit its covering
   `mise run test:bifrost:integration:oracle` results when available.
   Preserve the Postgres lifecycle and check the Vala command against
   `mise run test:postgres:inventory` if its wiring changes.
