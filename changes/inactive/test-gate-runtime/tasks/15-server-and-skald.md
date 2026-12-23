---
id: TASK-015
kind: implementation
status: superseded
spec: SPEC-test-gate-runtime
spec_revision: 2
requirements: [REQ-04, REQ-05, REQ-06]
depends_on: [TASK-006]
---

# Reduce repeated server and provider checks at their owners

Start with TASK-006's retained cases. Review only [expanded rows](../../../initiatives/test-gate-runtime/research/reduction-candidates.csv) under `crates/wyrd/` excluding `wyrd-ui/` (129 groups) and `crates/skald/` (47). Apply [the reduction rules](../../../initiatives/test-gate-runtime/research/reduction.md#what-earns-a-cut). The ledger flags four Wyrd and three Skald potential outright cuts. The first entry in each expanded deletion row is the survivor. Verify equivalent coverage before removing anything.

## Acceptance

1. **Server caller encounters a mapped error or limit (REQ-05, REQ-06).** Compare discovery inputs in `wyrd-config/src/discovery.rs` and the gRPC query and OTLP status matrices under `wyrd-server/src/` before retiring overlaps. Check exact downstream status, code and retry metadata. Consolidate compatible rows including `wyrd-auth/src/card_scope.rs` and `wyrd-sql/src/error.rs` with original numeric limits, serialized details and SQLSTATE distinctions. Keep real database guarantees and all three disputed SQL cases. A generic error cannot stand in for an exact one.
2. **Skald caller constructs and dispatches a provider request (REQ-04, REQ-05, REQ-06).** Confirm the retained cascade, echo and Anthropic wire proofs in `skald-agent`, `skald-runtime` and `skald-spec` cover the candidate removals. Exercise remaining rows such as `skald-agent/src/request_builder.rs` with exact provider variants, role ordering and original dispatch assertions. Preserve independently observable provider errors, stream and lifecycle boundaries. For each accepted family in both owners, demonstrate a plausible broken mapping, lost role or other changed output fails its specific label through the original entry point. Record old-to-surviving selections, removed work and rejected merges against the estimates of 198 and 62 fewer declarations.

Use affected focused tests and `mise run test:wyrd`, `mise run test:skald` and `mise run test:sql` for real SQL cases. Run `mise run fmt:check`, `mise run lints`, `mise run check:deps` and `mise run check:tenant-isolation`. No production code or migration changes.
