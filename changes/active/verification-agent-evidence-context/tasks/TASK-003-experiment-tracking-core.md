---
id: TASK-003
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-007, REQ-009]
depends_on: []
---

# Record and query Experiment Runs through the shared Rust client

A scientist can start two independent trials, see step metrics while they run,
finish or resume unfinished work, and query exact comparable results. This task
owns server behavior and the shared Rust client; TASK-004 supplies the complete
Python/TypeScript recording experience and publication/sampling helpers.

## Flow and owners

Use the [public interface](../spec.md#public-tracking-interface-appendix),
[schema appendix](../spec.md#schema-appendix-agreed-tracking-history),
[storage design](../design/experiment-storage.md) and
[simple lifecycle](../design/remaining-mechanics.md#1-approved-simple-run-lifecycle).
Extend the existing Cards and Run identity/registration owners, server request/
authorization handlers, Bifrost built-in catalog/recording/query owners and
wyrd-client. The existing observe Run construction does not register a tracking
trial: add the explicit tracking workflow without changing ordinary observe Run
semantics. ExperimentSpec currently authors membership/summaries; replace those
with derived tracking projections, not a second mutable registry.

Inputs are ordinary exact Experiment/Repository/Model/Data Cards, validated typed
tracking records and explicit Run lifecycle operations. Add the four approved
tenant-local built-ins through vala-bifrost-redux/src/tables/mod.rs and its catalog,
Scribe and Oracle owners. Preserve exact fields/types/nullability/managed columns,
Variant values and storage.objects authority. Registration stores only lifecycle
metadata. No admission ledger, multi-writer coordination or analytical SQL mirror.

The shared client provides consuming StartRun builder, typed Metric/Parameter,
bounded periodic delivery and explicit awaited end. Keep synchronous enqueue and
async IO distinct. The task includes Rust SDK exports and all shipped HTTP/MCP/CLI
tracking consumers, errors/schemas/docs and their journeys. Python/TS schema/Card
projections affected here update mechanically; their ergonomic recording wrappers
belong to TASK-004. Outputs are the real recording/read paths and exact Run queries
consumed by TASK-004/005; associations can link already registered Cards now.

## Acceptance scenarios, in implementation order

Append actual assertion locations, focused commands, RED/GREEN and limitations.

1. **Start, record, finish, read** (REQ-001–005, REQ-009). Through the public Rust
   client and real WyrdTestServer/Postgres/Bifrost, start a named Experiment trial,
   log a parameter and step metric, end, then read through the public query path.
   Observe exact Experiment/Run identity, values and honest pending/complete state;
   no read implicitly starts a writer. Current missing tracking resource should
   fail first. Add a second fresh trial, exact-ref start/missing-name declaration,
   explicit parent/child and independent histories; invalid/missing/closed parent
   cannot create a child or retarget an exact Experiment. Tier 1 journey; schema
   types/managed-column uniqueness also have canonical Tier 2/static proof.
2. **Observe an active sparse writer** (REQ-003, REQ-005). Log one metric and make
   no further logging call. Bounded public reads eventually see that step before
   end, without flush; later steps and repeated samples retain history/context and
   latest ordering. Local acceptance is not advertised as durable/visible. A
   controlled saturation/delivery failure is explicit with no silent loss, including
   final drain failure. Tier 1 client/server readback plus Tier 2 bounded-writer
   scheduling/error tests; no arbitrary sleep or fabricated visibility hook.
3. **Close and sequentially resume correctly** (REQ-001–004). After accepted
   records, stop the first writer without claiming success and resume the same
   unfinished Run. Preserve metadata, parameters and outputs; lost local buffer is
   not promised recovered. Finish/fail/kill transitions, same-status end replay,
   conflicting terminal end and post-terminal write/resume yield their specified
   results. Rust Drop does not perform blocking completion. Tier 1 lifecycle and
   Tier 2 delivery tests; do not manufacture simultaneous writers or leases.
4. **Validate and retry without changing history** (REQ-003–005, REQ-009). Use
   valid typed records, including Int64 edges and exact Model/Data context, then
   malformed values/timestamps/steps/references and an immutable-parameter conflict
   after resume. Invalid inputs cannot enqueue. Replaying an accepted transport
   operation preserves row counts; changed content with that identity conflicts.
   Distinct repeated samples remain distinct. Tier 2 validation/retry faults and
   Tier 1 real recording readback. No eventual query is a conflict-control shortcut.
5. **Search exact comparable results** (REQ-007, REQ-009). Record two Runs with
   different parameters, labels, metrics/contexts, associations and producing source.
   Public reads exercise the spec's AND filters, explicit latest-finished/complete
   versus best direction, null/missing metrics and bounded paging/cursor stability.
   Metadata changes do not redeclare Experiment. Producer commit remains distinct
   from review PR; absent provenance stays absent and URI is not fetched.
   Tier 1 Rust/HTTP/MCP/CLI consumers, plus query-projection Tier 2 tests. Foreign
   tenant and denied source access return no records/bytes (security authority).

## Verification owners and runners

Use wyrd-client/Rust SDK journey owners with real WyrdTestServer; Bifrost built-in
schema/projection tests belong to vala-bifrost-redux. Extend existing server/MCP/CLI
capability binaries instead of a disconnected fake tracking store. Existing runners:
`mise run test:rust-sdk:journey`, `mise run test:bifrost:journey:server`,
`mise run test:bifrost:journey:mcp`, `mise run test:cli:journey`,
`mise run test:bifrost:integration:redux`, and focused client/server unit tests.
Record new test names/selectors before RED. Required checks: Rust format/lints,
check:deps, check:tenant-isolation, codegen:check and any changed SDK projection
checks. No platform sampler, UI, or custom public sequence/end protocol here.
