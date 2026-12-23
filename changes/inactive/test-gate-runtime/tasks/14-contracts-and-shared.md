---
id: TASK-014
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-04, REQ-06]
depends_on: []
---

# Consolidate repeated contract and shared-library assertions

Use the [expanded review](../../../initiatives/test-gate-runtime/research/reduction.md#reading-the-ledger) and the `expanded` rows in [the ledger](../../../initiatives/test-gate-runtime/research/reduction-candidates.csv) under `crates/wyrd-spec/` (108 groups) and `crates/shared/` (69). Resolve each row from source and test identity. Use its retained behavior column as the starting comparison. Accept a group only if the same assertion shape or actual result eliminates work. Keep distinct failure branches independently selectable.

## Acceptance

1. **Author validates a contract (REQ-06).** Start at `crates/wyrd-spec/src/verification/plan.rs`. Compare each linear, diamond and disconnected graph with its exact ordered stages. A missing root or reordered diamond must identify the input. Retain cycle and missing dependency witnesses. Apply the same review to the remaining contract rows, preserving exact serialization, validation boundaries, negative inputs and fixed trace cardinalities. These tests stay pure.
2. **Caller uses shared behavior (REQ-04, REQ-06).** Begin with `wyrd-client/src/auth.rs` and `wyrd-semver/src/block.rs`. Preserve exact freshness decisions at 20, 30 and 120 seconds and both parsing paths with exact version text and display. For each remaining row, retain the original public call and expected result per label. Keep fixture, feature and process boundaries where prior state could mask a regression. For every accepted family in both owners, identify the failing assertion and show a wrong observable reaches it under the original call. A parser returning normalized text where exact spelling matters must fail the labeled input. Compare collected cases and net declarations with the estimates of 184 contract and 120 shared cuts. Document why rejected groups stay separate.

Run focused owner checks and the corresponding `mise run test:wyrd` and `mise run test:shared` selections. Use `mise run fmt:check`, `mise run lints` and `mise run check:deps`. No dependency expansion or modification of the underlying contracts.
