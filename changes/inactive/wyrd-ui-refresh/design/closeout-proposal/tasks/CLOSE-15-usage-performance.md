---
id: CLOSE-15
spec: SPEC-wyrd-ui-refresh
status: proposed
depends_on: [CLOSE-14]
---

# Usage accounting and Performance diagnostic dispositions

## Outcome and scope

Usage: eight sources, retained compressed storage, chart/projection/backlog/provisional notes. Platform Performance: existing metrics batch, subsystem-specific slow traces, Memory/all-subsystems, trace waterfall and range/replica controls. Data expiration uses its existing approved no-mock Settings reference.

This is a draft, not implementation authorization. P8 keep delivery DISTINCT; P9 keep subsystem qualifier. Q5 fixes viewer-triggered Usage query authority. No redesign of retained storage or meters.

## Existing owners and connected flow

Use findings-disposition.md's verified core owners and literal SQL below. Inputs are the authenticated viewer, explicit range/cut, exact Card/provider identity and bounded cursor. Outputs are independently loaded typed panel rows. Source authorization runs before source IO and filtering precedes pagination. No viewer query substitutes SYSTEM. Retain existing timeout/cancellation and stable problem responses.

## Ownership and dependencies

One implementer works in the core wyrd-ui-refresh checkout on change/wyrd-ui-refresh, one task at a time. You are not alone in the codebase: preserve other edits and adapt to them. Do not create or use per-task worktrees. Do not merge/finish an old branch, reset/stash/checkout, change Git identity, commit or push. The preceding task dependency includes sequential scheduling; proposal.md, Implementation order states the shared-file/domain dependency. Do not launch review; return the candidate to the maintainer.

## Mock panels and reference

Usage: eight sources, retained compressed storage, chart/projection/backlog/provisional notes. Platform Performance: existing metrics batch, subsystem-specific slow traces, Memory/all-subsystems, trace waterfall and range/replica controls. Data expiration uses its existing approved no-mock Settings reference.

Reference: changes/active/wyrd-ui-refresh/design/mock and, for Verify/PR/execution, changes/active/verification-workflow-ui/design/mock. Preserve recorded deviations in implementation-plan.md, Maintainer rulings. A new deviation or schema/engine/contract/harness addition requires maintainer approval first. All source locations in this task are on change/wyrd-ui-refresh at the initial bce7e1c5a unless a salvage branch is named.

## Final panel SQL and code

### Z1 — Usage delivery accounting

```sql
SELECT date_trunc('hour',hour_start) AS bucket,source,sum(bytes_delta) AS bytes,sum(rows_delta) AS row_count,sum(object_count_delta) AS objects
FROM (SELECT DISTINCT delivery_id,hour_start,source,bytes_delta,rows_delta,object_count_delta FROM bifrost.system.usage_hourly WHERE meter_version = 1 AND hour_start >= $1::timestamptz AND hour_start < $2::timestamptz) delivered
GROUP BY bucket,source ORDER BY bucket,source;
```

Daily view changes only date_trunc unit to day. Meter version 1 is current wyrd-spec/src/usage.rs:22; bind the owner constant rather than copy a magic value into the UI. Source has exactly eight approved enum values. Keep server-owned retained physical storage and projection/backlog/provisional metadata unchanged. Run report query as viewer; internal writer remains internal. No span-identity dedup.

### Z2 — Performance qualifier final code

```sql
-- No SQL replacement: keep TRACE_SUBSYSTEM and the existing registered-operation trace search.
```

Code: overview -> undefined, memory -> null, verification -> verification, bifrost -> bifrost, gateway -> gateway. Keep S/components/platform/telemetry/traces.rs:590-613; a matching child qualifies its HTTP-rooted diagnostic trace. Metrics remain one batched HTTP query per load under the existing platform authority. No root-service rule is applied to this private diagnostics subsystem.

## Renderer final code

Replace L/plot.ts:43-75 with the existing recordedSeries grouping at :90-103, retaining point values and server order. For each row: find/create line by typed identity; append {x: parsed timestamp, y: numeric value}; return lines. No add, rank, sort, tail fold or percentile reducer. Empty values remain gaps. Keep formatting and typed captions. Open in Query receives the exact producing statement and binds, including normalization/quantile SQL where applicable. Every chart-specific top/other rule lives in its own query, not the generic renderer. Owners: CLOSE-05 and CLOSE-06.

## Storage-specific verification contract

Every changed panel: two displayed populations (1 and 50, or the table's small/large retained fixtures) through the actual HTTP/UI owner, exact expected figures/order/cursors, denied grant and foreign parent/tenant cases. StatementCapture pins data and control counts separately and detects per-row calls. Bifrost EXPLAIN/EXPLAIN ANALYZE on multi-day published plus live data shows its actual time partition and stamped-dimension/Bloom file pruning; approved identity-only exceptions demonstrate identity/file pruning without falsely claiming time pruning. PostgreSQL EXPLAIN uses the applicable existing/proposed identity, latest, primary, listing or binding index; aggregate matching-range scans are distinguished from unrelated full-table work. Do not require Bifrost to have no sort. No performance benchmark or new harness. Record evidence on the actual final candidate; prior branch PASS records are not substitutes. Authority: design/closeout.md, A2-A4; AGENTS.md, Testing; current hard limit prohibits executing these checks today.

## Exact deletions and tests to rewrite

| ID | Exact core boundary | Replacement/owner |
|---|---|---|
| X27 | S/components/usage/service.rs:269-275 SystemReadAuthority for viewer reports; its SYSTEM-only read documentation :238-240. | Caller-bound report query; Z1 unchanged DISTINCT, CLOSE-15. Keep internal accounting writer/projector authority. |

Retain usage delayed delivery/duplicate identity behavior, test viewer denial and no SYSTEM substitution at report entry. Performance fixture: HTTP root with registered Bifrost child; preserve one batched metrics call. Walk expiration page without inventing unrelated SQL changes.

## Named branch salvage

None. In particular, no TASK-001 branch hunk enters core. The previous task may already supply shared kept behavior.

## Ordered acceptance and execution evidence

Implement cohesive behavior, then record actual focused commands/results and candidate identity here. Do not manufacture RED from environment or build failures. Use existing runners and StatementCapture. Scenarios define coverage, not a forced order or a new framework.

1. Open every named panel through its real HTTP/UI consumer and compare content, order, labels, links and interactions with the reference. Empty, loading, denied, unavailable and failed sources remain distinct. No count derived from a capped display list is labeled complete.
2. At 1 and 50 displayed rows (and the existing larger retained fixtures where applicable), assert the fixed data-statement budget in findings-disposition.md, Budget ledger. Capture total HTTP, PostgreSQL data/control/permission statements, Bifrost statements and dependent waves including shared layouts. No per-row reads; opening a continuation issues only that page, never page-one-through-N replay.
3. Seed multi-day Bifrost published plus live data and run EXPLAIN/EXPLAIN ANALYZE for each changed read shape. Show real time-partition and stamped-dimension/identity file pruning. Identity-only P10 reads explicitly demonstrate Bloom/file pruning and explain why time pruning is unavailable; do not invent timestamp windows. Do not require absence of a Bifrost sort.
4. For each changed PostgreSQL read, EXPLAIN at the large fixture proves the intended existing/proposed identity, latest, primary, listing or binding index. No per-row correlated lookup/count subplans. Mark a storage type N/A only when no read of that storage changes; counts over a matching range are distinguished from scanning unrelated rows.
5. Run as both a user and service account with scoped grants. Authorized panels expose only allowed tenant/parent/source rows. Without the needed grant the panel refuses and exposes no counts/identities from that source. A mixed-source derived query must authorize every source; independent authorized panels remain usable.
6. Re-run Open in Query on the exact producing SQL/binds and compare the displayed dataset. Browser only formats/layouts rows, never changes their measured population or mathematical values.

## Verification and handoff

Future execution only; none is claimed in this draft. Discover the owning mise task/selector before running the focused test. UI source changes require mise run ui:check; schema/generated contract changes also require mise run codegen:check. Use the narrow relevant Rust/PostgreSQL/Bifrost lane during implementation, not gate per scenario. No benchmark, new harness, ignored/weakened test or synthetic host load. Full aggregate and journey evidence is collected once in CLOSE-16.

Return implemented with exact behavior/verification evidence and limitations. Maintainer initiates review. Findings first compare the mock and plainness, name the user-visible defect or growing budget, and state the plain fix. After two FIX_REQUIRED rounds stop and escalate; do not automatically generate a third remediation or alter approved design.
