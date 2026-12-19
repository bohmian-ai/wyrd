---
id: TASK-004
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 4
requirements: [Q-1, Q-2, Q-3, Q-4, Q-5, Q-6, RT-4, RT-5, STORE-1, STORE-2, VIS-1, AC-2, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-003]
---

# Investigate a recorded result without losing context

Use the 003 application with 002 grants and existing Bifrost seeds. Begin with a password login and direct executions. Do not require new Card kinds, GitHub reviews or onboarding. Reuse 001’s Oracle submission observation. Own stream-drop and analytical cancellation controls. No new analytical SDK methods or generic query proxy.

Use the [predicate contract](../design/ui-architecture.md#predicate-contract), [pagination](../design/ui-architecture.md#agreed-pagination-consistency), [short links](../design/ui-architecture.md#agreed-short-link-persistence), [Verify and predicates](../design/ui-architecture.md#verify-read-contract-and-budgets), [read tables](../design/backend-reads.md) and [Home](../design/product-reads.md#home). In `crates/wyrd-spec/src` reuse `rum.rs` paging and `vala/api.rs` predicate shapes. In the server follow `components/rum`, extend `query/service.rs::{validate_predicate,stream_scoped_query}` at the authorized execution boundary.

The existing validation call alone adds a trip and cannot define each domain's columns. Compile against the selected domain in the read. Never concatenate user fragments. Move `app/lib/{verify,observe}-host.ts` and `packages/ui/src/lib/{observe,execution,schemas}.ts` product SQL and correctness assertions to their Rust owners as each consumer switches.

Follow the [task handoff](../acceptance.md#before-starting-a-task) and
[approved requirements](../spec.md). Use the [study assignments](../design/delivery-sequence.md#study-coverage)
and [command key](../acceptance.md#command-key). Record proof in each journey.

## Acceptance in delivery order

### 1. Find the right execution (Q-1/2/4)

Feed `components/verification/{routes.rs,service.rs}` typed search, summary and batched values. Through B, `app/lib/board.integration.test.ts:3454` starts at a password sign-in and the seeded direct executions. At line 3532 compare the clicked identity to a direct Bifrost input outside the measurement. Compare all 50 ordered execution identities from the independent Workbench seed with the returned page and navigation targets. Hold all three tenant POSTs before forwarding any. Release the page first, then the summary and both requested facets. Count a raw query under either mount as a failure. The legacy proxy can detect SQL but cannot prove an Oracle cancellation. Extend with direct HTTP and `pg_verification_routes.rs` for identical authorized IDs at 1 and 50, tied continuation and unfinished rows. Render rows before held support, fail one facet independently. Check open 3/1/5, closed 2/1/3, paging/sort/regroup 1/1/1 and closing 0 in HTTP/waves/Bifrost.

One label batch on demand. No extra warm catalog work. Compare exact results for unfiltered and 8,192-byte multibyte input. Reject 8,193 before trim, forbidden grammar, type errors and invalid URL without analytical work. Assert Q-2 error code separately from denial. Exercise dotted versus nested attributes, allowed scalar functions, grouped OR/AND, facet self-exclusion, late 300ms suggestions, unavailable discovery and preserved last valid draft result.

Use 003’s Rust launcher for the board cases. Replace B’s legacy SQL classifier with measurements of actual typed requests and server submissions. Preserve independent expected IDs outside the measurement window. Send transient typed POST failures through the real read, observe two retries with backoff, then manual retry. Never retry denial, cancellation, invalid input or mutation automatically. Demonstrate cancellation before submission and during collection, including resource release. Compare the SQLx and Oracle probes against known work and an extra submission.

### 2. Act on a pinned result (Q-4)

E extends `pg_verification_routes.rs:2814–2932` with a definition-only grant on the exact subject. Check the identical publication URL returns exact file and directory bytes for the execution reader and conceals both from the definition reader. Repeat after the cutover. Extend `VerificationControl::get_execution` and `service/{inspection,evidence,approvals,feedback}.rs`. With `pg_verification_runtime.rs`, `pg_approvals.rs` and B compare recorded IDs before and after cleanup, newer judgments and removed or denied definition. Queue state is for coordination only. Follow deep links before defaults, graph-first authored steps to exact invocations and authorized evidence.

Exercise every [optional read](../design/backend-reads.md#accounting-for-optional-work), including skipped branches. Hold visible five- and thirty-second polls over a tick. Stop hidden, terminal or departed polling. Race approval and cancellation, lose the response and fail readback. Assert one mutation and explicit unknown where necessary.

Retain E’s `pg_verification_routes.rs:3030` proof of retained direct and queued judgments.

### 3. Find a slow trace (Q-5)

Move `tenant-observe-*` and `tenant-rum-*` to typed reads. Compare Overview, Logs, Metrics, RUM, Traces and Spans against the [Observe table](../design/backend-reads.md#observe). Seed split conjuncts and a short matching child of the longest trace with an out-of-window parent. Compare global order, matching totals and whole-trace percentile population.

Inspect partitions touched. In B open a later span across a 10,000-start-time tie, fail and retry Load More, scroll to the end and check mounted 26px rows scale with the viewport. Exact link costs two parallel reads. Switch waterfall/tree/`TraceGraph.tsx` and dock locally with shared OTel and GenAI symbols. Disambiguate repeated span IDs by trace, switch log detail out of order and close without reloading.

Hold Metrics across workspace change, same-user relogin, Back and cross-tab logout. Deliver the old response last. Inspect DOM, cache and tab-local Recent. Navigate six distinct loaded records and reselect one. Assert at most five entries and no Recent fetch.

### 4. Resume from Home or author SQL (Q-6)

Replace `tenant-home`, query and dashboard loader orchestration with `components/analytics/service.rs` and shared Verify reads. In B and `pg_analytics.rs` delay inventory, deny selection, compare unset and empty layouts, preserve successful siblings and skip empty Service trends. Compare exact failure links.

Retain X’s real approval resumption, stopped-worker restart, visibility before paging, Home ownership and abandoned family-query cancellation controls.

Exercise schema discovery, Open in Query without execution, explicit run, preview, revision conflict, access loss and dashboard edits. Count distinct visible reads and four-way concurrency across duplicate pins and revision changes. Assert no reads on layout-only edits and no SQL accepted from built-in widgets.

Retain E’s `pg_analytics.rs:746` proof of viewer-scoped panel successes and refusals.

Retain E’s `pg_analytics.rs:1040` proof of fixed pin lookups across panel counts.

### 5. Return to a filtered view (Q-2/3, STORE-1 short links)

On Verify and Observe change zones across DST, brush, reset, page and restore. Compare resolved half-open instants, buckets, zero versus gaps and cursor binding. Hold Live on hover/focus/scroll through repeated and new arrivals. Count distinct arrivals and actual visible ten-second requests, pausing and coalescing.

Test Share only, fixed expiry before cleanup, long encoded URLs through ingress, denied and wrong-tenant resolution. Inspect stored fields, forced RLS, tenant-led expiry access path and one insert or one qualified lookup. Ordinary navigation never persists drafts. Resolve the saved revision and reauthorize before echoing any text.

## Completion

The authorized user follows a real Verify row into its exact result and trace, restores a shared view and returns to the same filters. Preserve denied controls, read budgets, pruning and partial failures. Hand off working inspection, dashboard execution and historical access for the declaration cutover.
