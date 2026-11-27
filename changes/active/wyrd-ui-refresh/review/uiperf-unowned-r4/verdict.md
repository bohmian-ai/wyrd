# UIPERF-UNOWNED remediation review r4

FIX_REQUIRED

## Immutable subject and scope

Repository: /home/thorrester/Documents/GitHub/wyrd-worktrees/review-uiperf-unowned-r4.
Base: b6cbc5f3cbd6f17716c85a9dae07aa028c4f7afd.
Candidate: d10625b2efdbe8027558796d76889fe3414a72b5, detached.
Prior reviewed candidate: bc8c0d1a99cc544b947b904b0ab1e3d7c706d629.
Approved contract: SPEC-wyrd-ui-refresh revision 6, approved;
spec.md blob ed0578a551feacaa589fa0e16c027f5473281699.

Original task: changes/active/wyrd-ui-refresh/tasks/UIPERF-UNOWNED.md.
Prior closure requirement: review/uiperf-unowned-r3/verdict.md,
findings-validation.md and UIPERF-UNOWNED-R3-finish-shared-bounded-root.md.
Original finding context: review/ui-performance-audit/UNOWNED.md.
All relative review paths in this record are under changes/active/wyrd-ui-refresh.

Reviewed git diff b6cbc5f3c d10625b2e and the affected remediation changes since
bc8c0d1a9. The first-parent chain contains change-branch merges d3a96a4df,
0aec30b45, 7711268bf and d10625b2e; production remediation is principally
a71d0e441 and da1b9fd9e, with evidence commits ead9a1501 and cec476b4c.
The cumulative base range identifies task changes without attributing unrelated
integrated change-branch work to this remediation. Prior unchanged evidence is
carried forward only for unaffected behavior.

Authority: current instructions; the revised wyrd-task-review skill in the
maintainer worktree; applicable AGENTS.md, including Testing read-budget rules;
changes/spec-driven-development.md; agent_docs/maintainer-style.md; TESTING.md;
architecture/wyrd-design.md and architecture/bifrost-design.md owning sections;
implementation-plan.md hard rule 2 and the 2026-11-26 rulings on Card inbound
references, UIPERF surfaces, option A, inbound related pages and intake attribution.

Only FIND-UIPERF-UNOWNED-1 is a closure subject. FIND-3 through FIND-7 remain
closed; no regression of those closures was established. UNOWNED-5 and
UNOWNED-11 belong to the separate PR review generations work and are excluded.
No benchmark is required or run.

## Independent coverage

The orchestrator established the subject and assembled this verdict. A fresh
remediation validator checked prior closure, affected producers and consumers,
contracts, assertions, measurements and execution evidence. A separate domain
reviewer checked persistent SQL, tenant handling, migration/backfill, the sole
relationship writer, index replacement, declaration resolution and both intake
completion paths. Its source-backed evidence is incorporated in
findings-validation.md, the single validation report permitted by this request.
That reviewer independently confirmed the residual root-budget proof gap before
retention. No reviewer validated its own new proposal.

Additional lifecycle, recovery, abstraction and broad repository specialists
were omitted: the affected workflow reuses existing owners, adds a conventional
covering index and immutable identity columns, removes unbounded hydration,
and changes attribution without a new protocol, cache or framework. The
validator retained coverage of all remaining repository and contract boundaries.

Navigation: wyrd-spec envelope/registry contracts; shared client Cards and SDK
projections; server cards service/routes and MCP get; SQL cards get, lookup and
relationships; Data detail and subject-host consumers; storage completion routes
and Card manifest verification; SQL EXPLAIN/capture, HTTP, UI and SDK journeys.

## Reconciled acceptance matrix

| Requirement | Implementation and proof | Result |
|---|---|---|
| Every get returns outbound relationships only | Shared envelope and service remove inbound hydration; HTTP, MCP, SDK and UI assertions cover corrected shape. omit_inbound and its raw UI bypass are removed. Lookup previews and deletion checks remain. | PASS |
| Data enumerates every related cursor, retains newest 30 raw rows | subject-host.ts pages related Verifiers; overview.ts readDrift chunks bounded UID sets and sorts/slices before decoding. ui-pages.test.ts:2704-2770 asserts 21 cursor pages, 21 drift reads with 50/20 UIDs, latest rows and late-page refusal. | PASS |
| Bounded, tenant-scoped related reads and index access | lookup.rs EXPLAIN assertions at 1,121 and 10,000 edges pin one inbound index range, 51 actual rows, no scan/sort, first and continuation pages. Existing capture tests assert one statement per related page. | PASS |
| Source identity writer/backfill and replacement index | 20261126070000_card_relationship_source_identity.sql backfills through tenant-qualified Cards, sets NOT NULL and creates card_relationships_inbound_page. relationships.rs derives identity from the source row. New index retains old tenant/target prefix. | PASS |
| Live by-reference reads and declarations | SELECT_BY_REF matches cards_identity_unique live predicate. 20261024000000_flat_card_identity.sql removes space. SQL live/expired/UID tests, root EXPLAIN and existing declaration journeys support option A. | PASS |
| Intake creator attribution on both completion paths | Manifest verification and completion route use Card creation attribution. Real reconciler journey asserts late completion 200 and exactly one inventory row under declarer. Added UID read is the explicitly accepted write-path read. | PASS |
| Root read budget pinned at two sizes | pg_card_declaration_route.rs:6044-6163 compares combined captures at 1 and 1001 sources and excludes inbound SELECT, but has no numeric/nonempty or separate per-route count assertion. A fixed extra read passes. | FAIL: FIND-UIPERF-UNOWNED-1, EVIDENCE_GAP |
| HTTP/waves/latency table and measured provenance | Task before/after sections distinguish derived SELECTs, measured requests/waves/medians and EXPLAIN facts. Current table is consistent with inspected paths and prior measurements; it cannot replace the missing numeric root assertion. | PASS evidence record; root proof remains FAIL |
| Correctness, tenancy, audit, durability, contracts and proportionality | Independent affected-path review found no material regression; focused HTTP/UI/SDK/MCP evidence remains applicable. Contract ownership, generated parity, errors and rustdoc were checked. No cache, materialized view or framework introduced. | PASS |

Supporting migrations: 20260601000018_card_relationships.sql establishes
tenant-qualified relationship foreign keys and RLS;
20261024000000_flat_card_identity.sql establishes live Card identity and
relationship uniqueness; 20261126070000_card_relationship_source_identity.sql
provides the inbound range index and immutable source projection. The latter's
tenant/target prefix preserves the indexed delete-time existence read.

## Verification and convergence

Supplied review-uiperf-unowned-r4-checks.log ends exit 0: workspace and server
Clippy, TypeScript native/package build, UI checks with 194 passing tests and
codegen synchronization. Task evidence records focused SQL EXPLAIN/capture,
47/47 declaration-route tests, UI journey and affected SDK/MCP passes. Assertions
were inspected independently; these recorded database journeys were not rerun
here. Python checks rely on task evidence and valid carried-forward results;
the supplied check log does not itself record them.

Review-time git diff --check b6cbc5f3c d10625b2e passed. The read-only command
mise exec -- docker info --format '{{.ServerVersion}}' failed with permission
denied at the Colima Docker socket, preventing repository Postgres repetition.
This execution limit does not excuse the available test's inadequate assertion.

This round resolves the prior implementation issues and the maintainer's amended
SQL/intake requirements. The sole residual issue is incomplete mandatory proof,
not an implementation regression, expanded behavior or need for redesign.
Correction is bounded to the existing root capture test and its execution record.

Retained finding: FIND-UIPERF-UNOWNED-1, defined in findings-validation.md.
Remediation: UIPERF-UNOWNED-R4-pin-root-statement-budgets.md.
Source and tests remain unchanged; only this review directory contains new records.
