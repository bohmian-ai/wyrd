---
id: TASK-009
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-04, REQ-06]
depends_on: []
---

# Reuse Bifrost registrations and published inputs within each journey

Use the four [initial groups](../../../initiatives/test-gate-runtime/research/bifrost.md#concrete-pilot) and five [single-node groups](../../../initiatives/test-gate-runtime/research/bifrost-journeys.md#forge-and-scribe) under `crates/wyrd/wyrd-testing/tests/bifrost/`. These are the nine Bifrost `original/journey` ledger rows. Keep process isolation between groups, owning module filters, profiles and nextest exclusivity. Do not absorb the optional Oracle peer clusters.

## Acceptance

1. **SDK client registers and reads data (REQ-06).** Start with `server/pg_bifrost_e2e/`. Register, append and publish the two Model requests once, check typed rows, nested projections, filters and JSON key lookups and attempt duplicate registration last. Exercise the orders timestamp inputs with their actual offsets and UTC, local and typed projections. Keep invalid inputs independent. Preserve the signal and timeline cases' exact identities, visibility and ordering. A cached or fabricated response that ignores a predicate must fail the corresponding labeled read.
2. **Storage and verification clients drive the remaining groups (REQ-04, REQ-06).** In `forge/live_rewrite.rs`, `scribe/{write_read,ingest_bounds}.rs` and `server/{verification_runtime,pg_bifrost_e2e/variant_tables}.rs`, share only compatible registration and setup. Retain real append, promotion, rewrite, scoped correlation, limits, atomic refusals, cancellation and nested type checks. Prove each rejected write leaves the original state unchanged. Separate cases where earlier inserts affect capacity or global counters. Record starts against 16 → 4 and 13 → 5 estimates and map every old assertion to a step. Close the deployment on success and failure.
3. **Rust SDK caller diagnoses invalid SQL (REQ-04, REQ-06).** Apply the [one approved SDK consolidation](../../../initiatives/test-gate-runtime/research/rust-sdk-journeys.md#where-sharing-works) in `sdks/wyrd-sdk-rust/tests/integration/query_bifrost.rs`. Prepare one live unflushed table via `live()`. Submit all five invalid inputs, checking the exact `WYRD_VALA_400_QUERY_INVALID_SQL` code and each required fragment for three misspelling shapes, type mismatch and ambiguity. Wrong suggestions must fail even when the code matches. Keep authorization and mirrored outcomes independent. Run `mise run test:rust-sdk:journey`.

For each merged family show the actual failing step for an incorrect observable, including an incorrect signal value and timeline ordering. Use `mise run test:bifrost:journey` and `mise run test:bifrost:gate` to check standalone and aggregate coverage, including ignored filters and selected binaries. Run `mise run fmt:check`, `mise run lints` and `mise run check:tenant-isolation`. No change to production publication or durability.
