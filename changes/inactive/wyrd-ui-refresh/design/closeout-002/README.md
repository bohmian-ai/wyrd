# CLOSE-002: Observe and Verify reconciliation

Status: finalized by maintainer approval, 2026-12-01. Source inspection was
performed at `b857207b5`. Distinct-Service counting and the main Verify
Repository facet are approved; requirement filtering is excluded. Implementation,
native SQL verification and predecessor acceptance remain separate work.

## Outcome and boundaries

An engineer can investigate telemetry, find verification work and open its
exact retained evidence with consistent filters, bounded pages and independent
section states. Reconcile the integrated implementations and original
remediations; retain correct behavior rather than rebuild earlier tasks.

This folder is the entry point for CLOSE-002 decisions. Exact SQL and page
behavior stay in the existing per-page owners; do not copy them here or create
another ledger. Update those owners when a decision changes, keeping this file
as a compact implementation map.

## Implemented consumers → owning contracts

Code paths below are relative to `crates/wyrd/wyrd-server/wyrd-ui/`.

| Current consumer | Reconciliation and exact query owner |
|---|---|
| `observe/overview/+page.server.ts`, `+page@[tenantKey].svelte`; `observe.ts::overviewQueries/loadObserveOverview`; `observe-host.ts::overviewDashboard` | [Overview](../closeout-001-sql/observe/overview.md): retain the nine existing reads plus the approved distinct-Service count, root tiles/trends, entry-span Service preview, selectors, failures and Save as dashboard. Apply approximate percentiles, range-start bins, 12-row/error-rate preview and independent loading. The full count is distinct Service names, independent of preview rows. |
| `observe/+layout.server.ts`, `+layout.svelte`, `+page.server.ts`; `observe.ts::listQuery/countsQuery/traceOverviewQueries` | [Traces/Spans](../closeout-001-sql/observe/traces.md): child-matching discovery, existing keyset lists, one visible-ID summary, three charts/two totals, lazy facets and exact waterfall/span inspection. |
| Same Observe host; `observe.ts::logTimelineQuery/detailQuery` | [Logs](../closeout-001-sql/observe/logs.md): retain paged list/timeline/detail, plain on-open facets and shared predicate validation. |
| `observe/metrics/+server.ts`, Observe layout/state; `observe.ts::loadMetric`, metric/histogram owners | [Metrics](../closeout-001-sql/observe/metrics.md): selected metric meaning and one active view; use its linked complete SQL files, controls, cadence refinement and complete budget. Replace browser histogram math; preserve integer values and unsupported families' inspection. |
| `observe/dashboards/**`; `dashboards-host.ts::dashboardView/dashboardLoader`; shared analytics executor | [Dashboards](../closeout-001-sql/observe/dashboards.md): preserve durable editing, revisions, sharing, typed variables, exact pins, deduplication, four concurrent reads and local failures. Apply approved SQL-owned time correction at its existing owner. No StatStrip rewrite. |
| `verify/+page.server.ts`, `+page.svelte`, `verify/support`; `verify-host.ts`, `server/support.ts` | [Verify overview](../closeout-001-sql/verify/overview.md): real 51/50 cursor pages, separate charts, lazy facets, optional PR metadata and independent sections. Keep Status/Verdict discovery; requirement filtering is excluded. The Repository facet and 5-default/12-all-open ceilings are approved in that page. |
| `verify/executions/[executionId]/**`; `execution.ts`, `VerificationExecution.svelte`, execution URL/schema adapters | [Execution](../closeout-001-sql/verify/execution.md): existing inspection/actions, shared unfinished metadata, paged frozen-source summaries, accepted-result drift history and selected-only details/outputs/feedback. Preserve cancel/approval/feedback/download behavior. |
| `repositories/[name]/pulls/[number]/**`; `repositories-host.ts`, `observe.ts::loadReviewSets`, `ReviewSets.svelte` | [PR](../closeout-001-sql/verify/pr.md): flat history/member pages, exact generation/provider identity, batched summaries then selected requirements. Remove JSON membership, guessed time windows and label hydration. |

`observe.ts`, `schemas.ts`, portable contracts/loaders, `node.ts` and components
are shared owners: keep supported library/host consumers working. In particular,
reuse `schemas.ts::EXECUTIONS` for range/ID/binding modes; no second reducer,
member API or table. Chart shaping only groups/formats SQL-produced points;
remove generic summation/ranking/tail folding in `plot.ts::timeSeries` while
preserving each chart's approved SQL-owned ranking and authored chart contract.
Expose the actual expanded SQL/binds through Open in Query and saved copies.

## Predecessor and original-work reconciliation

[CLOSE-001 execution state](../../closeout-001-state.md) is authoritative for
progress: it remains under remediation/review. Consume its reviewed integrated
output when available; do not alter its worktrees or reopen its design.
Its adapted flat PR writer/table, registration, Repository-parent permissions,
asynchronous outbox and retained Oracle fixes supply CLOSE-002's PR reads and
native proof. Existing StatementCapture/native-test plumbing is reused.
The state explicitly assigns stale `loadReviewSets` fields and the resulting
`VerificationExecution.svelte` `generation` type error to CLOSE-002; reconcile
the connected loader/types/component/routes rather than patching one access.

The [original audit](../../review/complexity-audit/report.md),
[findings](../closeout-proposal-r2/findings.md) and
[deletion candidates](../closeout-proposal-r2/delete-list.md) explain defects,
not current replacement authority. Findings 1/2, 6–9, 16/17, 19/20, 27/28 and
subject-filter consistency belong in this reconciliation. Later page contracts
supersede root-only Service rows, Card-description hydration, new execution
projections/APIs, simplistic counter differences, StatStrip rewriting and
PR-history ACK/recovery proposals. Delete only machinery whose actual callers
are replaced; preserve the exported StatStrip and unrelated library behavior.

Retain TASK-002's contextual drill-down, GenAI removal, copy-to-dashboard and
section isolation, plus TASK-003's Dashboard edit/share/revision/authorization
journeys. Service charts/Card placements stay with CLOSE-003. The original
disposition assigns RUM panel simplification to CLOSE-003; its placement under
Observe does not silently move it. Query workbench/profile and platform
Performance outcomes remain in final integrated reconciliation in CLOSE-003;
CLOSE-002 preserves their navigation/SQL handoffs. Accounting, Gateway and
expiration outcomes likewise retain their existing CLOSE-001/003 boundaries.

## Observable proof and handoff

Reuse `src/lib/ui-library{,.integration}.test.ts`,
`ui-pages{,.integration}.test.ts`, `ui-fixtures.ts` and Dashboard owner tests.
Replace packed-shape fixtures/assertions with observable populations,
ordering, cursor continuity, bound filters, accepted-result selection and local
denials. Hold one response to prove other sections render; supersede a filter
load to prove stale results cannot replace it. Exercise one real hover→click
preload reuse journey and exact generation/member navigation.

Capture analytical, control/auth and browser HTTP costs separately at two
sizes (1/50 rows; 1/24 Dashboard panels). Reuse predecessor StatementCapture
and native EXPLAIN/published-file fixtures: demonstrate relevant time/identity
pruning and actual scans, including explicit identity-only exceptions. SQL
LIMIT and old PASS records do not prove scan work. Metrics compositions and
Recorded-points cursor ties require native verification, not renewed approval
of their settled calculations. Correct private binds/types/cursor construction
without changing stored contracts or silently losing tied rows.

Execution runs `mise run ui:check`, affected existing native/browser journeys,
and `mise run codegen:check` when registered schemas change; changed Rust owners
also run their focused lanes. Actual commands/results belong in the later task.
Do not start another test harness, benchmark or automatic review loop.

The design is finalized and its approved amendments are recorded in
[spec revision 7](../../spec.md). The single proposed implementation task is
[CLOSE-002](../../tasks/CLOSE-002-observe-verify-reconciliation.md). It owns the
queries and page wiring above, with real predecessor consumption and focused
native/browser/read-budget proof. Planning does not start implementation.

Overview has ten plain reads, including a full distinct-Service count. Main
Verify has five default/twelve all-open analytical reads; its Repository facet
uses existing subject identity. Requirement filtering and its writer/staging/
schema machinery are excluded. Existing execution/PR requirement inspection
remains intact. Native verification and reversible private factoring remain
execution work, with CLOSE-001 acceptance separately controlled by the caller.
