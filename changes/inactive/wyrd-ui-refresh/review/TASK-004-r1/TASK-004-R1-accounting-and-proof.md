---
id: TASK-004-R1
kind: remediation
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 4
parent_task: TASK-004
remediates: [FIND-TASK-004-1, FIND-TASK-004-2, FIND-TASK-004-3, FIND-TASK-004-4, FIND-TASK-004-5, FIND-TASK-004-6, FIND-TASK-004-7, FIND-TASK-004-8, FIND-TASK-004-9, FIND-TASK-004-10, FIND-TASK-004-11]
---

# Complete Usage accounting, consumers and proof

Original task: `changes/active/wyrd-ui-refresh/tasks/TASK-004-usage.md`.
Reviewed base: `0fcf7c6daae6c28d482b2894379af68d754213e8`.
Reviewed candidate: `34e9401cf19acca6fc9cc3745f428a412f081f86`.
Validated diagnoses and source locations: `findings-validation.md` in this directory.

## Outcome and scope

Complete the original tenant Usage flow: accepted rows and opaque objects reach
once-only accounting through recovery, authorized consumers receive exact results
with honest freshness, and Usage follows the approved mock with sufficient
connected proof. This is one remediation of TASK-004 under settled revision-4
behavior. The original task metadata's revision 2 does not narrow that behavior.

Preserve the shared background meter, existing publication transaction, process
Scribe outbox, tenant boundaries and ordinary append ACK path. No new collector,
foreground usage work, low-level PUT metering, commercial billing/caps or benchmark
is authorized. Do not weaken Scribe integrity checks. Physical expiration and the
configured retention integration in S05b remain dependent on TASK-009; do not
implement or claim its unmerged behavior here.

## Diagnosed gaps and correction boundaries

### Replay custody — FIND-TASK-004-1

REQ-012, REQ-014 and REQ-015 require supported retries and delayed offers to preserve
once-only intake. The completed-upload path offers the same intake identity for
every reconciliation, but ordinary `storage.objects` receipts can be cleaned while
that completed upload remains replayable. Separately, usage custody completion
deletes both delivery and contribution payloads immediately; an earlier sender can
still hold a delivery after takeover. Once its ordinary receipt is cleaned, that
old offer can append the same deltas again. The existing tests exercise immediate
replay or cleanup before another old offer, not the complete lifetime boundary.

Correct at the existing ObjectInventory/completion and usage custody/receipt
owners. Preserve durable recognition until an old offer is no longer possible,
including delayed senders and queued attempts. Compact identity custody may outlive
payload custody; do not retain request history or WAL forever by default. A
process-local set or a longer arbitrary retry timeout does not establish the
required lifetime invariant. Keep independent identical-content uploads distinct.

### Retained binary producer — FIND-TASK-004-2

REQ-012 and REQ-014 include newly captured retained binary content. Existing
`components/gateway/capture.rs::PayloadObjects::persist` stores selected binary
payloads directly and publishes their references without ObjectInventory
completion. Its reference fields can be metered while the retained bytes remain
absent from object-content intake and the inventory-based storage measure.

Connect logical completion at this existing producer to the shared inventory and
background meter, with stable new-intake/reconciliation semantics. Preserve
asynchronous capture, its failure isolation and tenant ownership. Do not meter
physical storage writes indiscriminately or add a separate usage event.

### Freshness before publication — FIND-TASK-004-3

REQ-016 explicitly includes staging/publication dwell. `UsageCustody::freshness`
observes published contributions, while `UsageReports::read` derives provisional
status from that queue or an open requested range. Accepted old-hour intake can
remain unpublished while a closed-range report shows no backlog and appears
complete. The existing backlog journey reads after publication.

Expose the outstanding prepublication interval through existing accepted/staged
custody and the server-owned freshness contract. Cover accepted data waiting for
staging as well as staged data waiting for publication; an apparently current
projection time alone must not certify completeness. Preserve the explicit
restriction against append-side usage counters, locks, sends, timers or waits.
Keep missing accounting distinct from recorded zero and preserve original-hour
attribution after delayed publication.

### Public Rust consumer — FIND-TASK-004-4

REQ-030 and first-class SDK ownership require the Rust SDK projection. The shared
client exports Usage, but the enumerated exports in
`sdks/wyrd-sdk-rust/src/lib.rs` omit the handle and its public type module. Existing
Rust usage journeys import the internal shared client and cannot detect this.

Extend the existing thin Rust SDK re-exports. Use the supported public package in
focused import and server-backed consumption proof. Reuse the existing transport
and typed contracts; add no second client implementation.

### Exact data-bearing proof — FIND-TASK-004-5

REQ-016 and REQ-030 require exact daily/hourly results through shipped consumers.
Python, TypeScript and MCP Usage journeys read an uncontrolled empty report and
assert shape or self-consistent sums. The daily query-count call does not assert
its buckets or totals. These are evidence gaps, not established numerical bugs.

Extend the existing focused journeys with known accepted/projected input and
assert exact nonzero bytes, rows/objects as applicable, source identity, range and
bucket values. Prove actual daily aggregation over known original-hour deltas.
Preserve existing negative, denied and tenant-isolation checks. Use the existing
server and persistence controls; production changes are unnecessary unless a
behavioral assertion exposes a defect.

### Public descriptions — FIND-TASK-004-6

REQ-030 requires literal, accurate consumer contracts. The MCP Usage descriptor
says retained storage is absent although successful reports include it. The Python
public read stub says hour is the default although the wire default is day.

Correct those descriptions at `wyrd-server/src/mcp/usage.rs` and
`sdks/wyrd-sdk-python/python/wyrd/usage/__init__.pyi`. Preserve the existing wire
behavior. Source/catalog review establishes description parity; include the
default-day assertion in the data-bearing proof where useful.

### Mandatory Rust documentation — FIND-TASK-004-7

The root Rust documentation gate applies to changed private and test items too.
The validated record names missing intent documentation on new helpers and missing
Errors sections on fallible meter helpers, including `ingestion_hours`,
`object_intake`, `child_sizes`, `add_list` and `add_runs`.

Document the task's new or materially changed Rust items with their intent,
workflow role, invariants and applicable Errors/Panics sections. Keep this bounded
to touched code; do not change runtime behavior merely to satisfy documentation.

### Approved chart axis — FIND-TASK-004-8

REQ-001 and the mandatory mock rule require the approved fixed decimal-GB axis.
Production switches to bytes/kB/MB for smaller peaks; the task explicitly records
this difference as awaiting ruling. Data availability does not prevent GB display.

Restore the fixed GB presentation at the Usage page. Any alternative requires an
explicit recorded maintainer ruling; none is assumed by this remediation. Preserve
the separately approved eight sources and stored-byte/Not measured presentation.

### Connected browser proof — FIND-TASK-004-9

REQ-001, REQ-016, REQ-030 and repository journey rules require the actual
browser/session/BFF/server consumer path. The current `ui-pages.test.ts` calls the
load with a fabricated session API and renders fixtures. Supplied screenshots
support appearance, but neither those images nor the component test establishes
real navigation, authorization, data-bearing export or error interactions.

Add focused Usage coverage to the existing identity-UI integration harness with a
real server, accepted/projected input and real tenant session. Assert exact visible
totals/export, period and view changes, refusal/isolation, unavailable accounting
and actual request counts. Reuse existing environment and fixture seams. Do not
replace this with additional fixture-only tests or add production scaffolding just
to manufacture historical RED.

### Avoidable catalog fan-out — FIND-TASK-004-10

The mandatory query rule applies beyond Oracle statement count.
`BifrostCatalog::stored_bytes` enumerates tenant tables and then loads each table
and its manifest state directly, bypassing the owner's batched cut and immutable
metadata/manifest caches. The two-Oracle-query regression cannot detect that
table-count growth or repeated unchanged-snapshot work.

Reuse the existing BifrostCatalog batched read-cut and shared metadata/manifest
cache mechanisms for the exact current-live-file measure. Preserve tenant binding,
replacement/deletion correctness and the approved inventory measure. Necessary
cold manifest enumeration may remain; distinguish it from avoidable catalog N+1
and repeated immutable reads. Do not substitute `vala.file_list`, historical
snapshots or an ingress-period filter for retained bytes now. Protect the actual
catalog/metadata read shape with focused multi-table and repeated-read proof, in
addition to the existing Oracle statement check. Update the original task's audit
to report the complete read costs and the mandatory outside-SQL aggregation
observations accurately.

### Legend state — FIND-TASK-004-11

The mock preserves selected series across Chart/Table transitions. Production
stores hidden series inside StackedBars, then unmounts it when Table is selected;
returning to Chart restores every series. No exception is recorded.

Preserve the Usage page's series selection across those view changes, matching the
mock. Keep this presentation state local to the existing owner; no backend change
is required. Include the hide-series → Table → Chart interaction in focused proof.

## Observable closure scenarios

These extend the original scenario entries; record actual assertions, exact
selected commands and candidate-bound results there rather than creating another
implementation ledger. They define required proof, not execution order.

| Closure | Findings and existing scenarios | Observable result | Narrowest credible owner/tier |
|---|---|---|---|
| Recomplete after receipt cleanup | 1; S03b/S04d | A retained completed upload remains one object/content charge after ordinary receipt cleanup and cross-generation reconciliation; a distinct upload counts separately. | Existing storage completion server journey plus real receipt-custody seam. |
| Old offer after takeover | 1; S04c/d | A delayed original delivery offered after takeover, checkpoint and eligible cleanup does not change exact totals; required compact recognition survives. | Existing SQL custody/cleanup integration and Scribe recovery journey. |
| Captured binary intake | 2; S01c/S03a/b | A supported Gateway binary capture contributes accepted content once, appears in retained storage when applicable, remains isolated, and retry/recovery adds no new charge. | Existing Gateway capture/storage/inventory seam and real consumer journey. |
| Accepted but unpublished | 3; S02c/S05c | During staging/publication delay, a closed old-hour report remains honestly provisional with dwell/backlog information; admitted appends still ACK; later projection updates the original hour once. | Existing Scribe server recovery journey and source-based foreground wait audit. |
| Public Rust SDK | 4; S05a | Supported Rust package imports handle/types and reads exact nonzero tenant usage through the server. | Public Rust SDK compile/import plus focused server journey. |
| Data-bearing language/protocol and day | 5; S05a/b | Known accepted input reaches Python, TS and MCP with exact nonzero source/bucket values; known hourly deltas combine into the correct UTC daily result. | Existing SDK/MCP server journeys and focused Rust daily read. |
| Accurate descriptions/docs | 6,7; REQ-030 | MCP and Python descriptions match storage/default-day behavior; changed Rust items meet the explicit rustdoc gate. | Source/catalog inspection, existing default query assertion, affected format/lints/types. |
| Mock chart interactions | 8,11; S05d | Sub-GB input retains fixed GB axis in both modes; hiding a series survives Table then Chart. | Existing component interaction proof plus actual page/mock visual comparison. |
| Real browser path | 9; S05a/c/d | Real signed-in Usage shows/export exact data, reloads once for period, performs no read for view/export, and preserves denied/unavailable and tenant semantics. | Existing identity-UI real-server integration harness. |
| Complete read-shape regression | 10; query audit | Multiple tables and unchanged repeated snapshots reuse batched catalog/shared immutable caches; required cold work is counted separately; Oracle count remains correct. | Existing Bifrost catalog integration/Usage server journey with actual read instrumentation. |

## Runners and handoff

Read the owning `mise.toml` tasks and revised TESTING.md first. Run Cargo-backed
commands sequentially. Use `scripts/postgres/with-test-postgres.sh` for
Postgres-backed proof, with the existing migration inner task and exact focused
nextest selectors in the existing `scribe`, `integration` and MCP targets. Confirm
actual names after adding tests; do not invent selectors or accept zero selection.
The existing Scribe proof owner is `wyrd-testing/tests/bifrost/scribe/usage.rs`;
custody proof is `vala-sql/tests/integration/pg_usage_custody.rs` and
`pg_scribe_batch_commits.rs`; storage completion proof is the existing Card route
integration owner. Reuse the existing capture/Gateway runner for retained payloads.

Use the existing Python `tests/integration/test_usage.py`, TypeScript
`tests/integration/usage.test.ts`, and MCP usage integration module. Prepare native
artifacts once and reuse them until native inputs change. Actual browser proof
uses `test:identity:ui` and its existing inner/suite environment owner, selecting
the focused Usage integration case. `ui:check` alone excludes that required path.

Run affected format/lint/type checks, `ui:check`, contract/projection checks when
their inputs change, and relevant tenant/storage checks. Do not run a broad gate,
full unrelated journey suites or benchmarks as a remediation checklist. Record
the complete query audit and matching light/dark narrow/desktop visual evidence.
Evidence-only corrections need no production churn. Preserve prior valid evidence
when its inputs remain unchanged.

This review sandbox could run the tenant-isolation source check and diff checks,
but the canonical Postgres wrapper was denied Docker socket access before tests.
That setup limit is not a product defect. The supplied warm build cache lies
outside this checkout's writable roots; no new build was run here. Remediation
must provide valid execution evidence in the repository-managed environment.

Return a new immutable candidate and the original task's updated evidence for
focused independent re-review. Do not merge, push or initiate a new feature track.
