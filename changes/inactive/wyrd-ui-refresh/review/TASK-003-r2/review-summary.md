# TASK-003 r2 review summary

Recommendation: FIX_REQUIRED for existing FIND-TASK-003-13 and FIND-TASK-003-15
only. Population and the remaining required r1 findings are closed. No new
spec decision, production change or review-scope expansion is required.

## Scope and boundary coverage

Read the revised wyrd-task-review skill, TESTING.md, implementation-execution.md
and spec-driven-development.md from the maintainer-named wyrd-ui-refresh
checkout; local AGENTS.md, maintainer style, Python/TS/SQL directory rules,
the UI skill, approved spec revision 4, task and prior validated findings,
implementation-plan hard rules and dispositions, and owning Saved analytics
architecture/security/Oracle sections. CodeGraph preceded source tracing.

The fresh remediation reviewer covered all prior closures and touched paths:
spec validation; analytics persistence/authorization/sharing; exact-pin
resolution; Oracle population; Service/dashboard BFF and browser consumers;
mock proportions; Python native projection/stubs; real assertion bodies and
supplied execution evidence. Prior unchanged acceptance evidence remains
applicable. Merged TASK-004/006/007 changes are not treated as new TASK-003 work.
The merge preserves both population and profile in QueryArguments, analytics
runs without profiling, and catalog order follows the integrated server.

No added specialist is necessary: fixes remain bounded at previously reviewed
owners and introduce no new security, lifecycle, persistent-data, recovery or
abstraction boundary. Exact revision traversal, tenant-scoped transactions and
request-local memoization were checked directly. There is no new coordination
protocol, durable cache, global state, exactly-once extension or generic
framework. The single fresh remediation validation follows the revised skill.

## Actual route query audit

Counts below are Bifrost SQL executions, not HTTP calls or table scans. A
refused query can stop before an actual read decision. U(X) means distinct
prepared SQL/binds/population within one execution request. Deduplication
does not cross requests. A single authored SQL query may scan several tables.

| Route and interaction | Bifrost SQL executions and dependency flow | Regression evidence |
|---|---|---|
| Service Charts load or range change | Four fixed queries plus every declared chart, batched in groups of at most 24 panels; total sum of U(batch). Normally 4 + D distinct declarations. One list is Postgres only. A family dashboard adds U(family panels). Family execute starts from the list independently of the unsaved batches. | Browser counts 5 on load with one declaration and 6 with one family chart; HTTP tap confirms list/execute counts. |
| Service editor open/fill/close | 0. Pure local state. | Browser HTTP silence; no execution route called. |
| Service Preview | 1 scoped analytics query. | Actual counter delta 1 and one execute request. |
| Save Service family chart | One associated-chart EXPLAIN plan, no result-row read; saved-only dashboard placement adds no EXPLAIN. Then normal Service reload. Associated inline dashboard queries would each be planned. | Existing real save/reload journey and source; count formula above. |
| Save declared chart edit | Card declaration then normal new-version load. | Browser verifies new release/query/bindings and preserved old release. |
| Service Open in Query | 0 SQL executions from the link itself; Query initializes catalog/describe metadata. Scoped Run submits 1 analytics query. | Browser asserts exact SQL/params/service_uid and scoped result population. |
| Dashboard library | 0; one Postgres asset list. Creating an empty dashboard also executes no Bifrost read before its destination loads. | HTTP tap and source. |
| Dashboard open | U(visible panels), at most 4 concurrent. Asset GET and chart-list GET are metadata only and start beside execution; URL variables alone require definition before execution. Existing browser fixture's two identical reads give U = 1. | HTTP and /run counts only; actual page Bifrost-count assertion remains FIND-TASK-003-13. |
| Dashboard range/selection change | U(visible panels), once through /run. Existing two-panel fixture should add 1 actual read. | Same retained evidence gap. |
| Dashboard Edit/move/resize/add/drawer/Share UI | 0 data queries. Opening Share reads access metadata; grants/revokes mutate role bindings and reread access metadata. | Browser HTTP silence for layout-only state; source confirms no Bifrost execution. |
| Dashboard Save | Metadata update, then normal load and U(visible panels). Private library save does not plan SQL. | Real stale-save/pinning/reopen journey; actual per-page counts remain missing. |
| Dashboard Preview | 1 analytics query. | Shared route/owner and Service preview connected proof; dashboard source preserved. |
| Dashboard Duplicate | Metadata copy, then destination's U(visible panels). | Real duplicate/open journey. |

The four fixed Service queries are verification results, gateway usage,
signals and metrics. They contain five source-scan occurrences because signals
reads spans and logs. Every fixed source scan carries lower and upper time
bounds; aggregation stays in SQL. Metric discovery is one grouped read,
with rows partitioned for rendering without per-name queries. The cost caption
keeps the expressly accepted conventional sum of fetched buckets. There is no
new inexact aggregate finding. User-authored SQL controls its own time binds;
the contract does not promise automatic time predicates for arbitrary SQL.

Oracle adds Service union restrictions to each scan before joins/aggregation
and retains tenant/table/verification authority. Production analytics SQL
uses TenantConn. No missing tenant restriction or new pruning regression was
found on the changed paths. Saved execution metadata now resolves distinct
exact pins once: dashboard row/revision plus two reads per distinct chart pin
and two per distinct query pin, instead of multiplying by placements. Other
authority and selected-Service reads remain separate required metadata reads.
Independent family/batch requests and dashboard initialization reads are
concurrent; dependent authorization/pin reads retain their existing owner.

## Coverage for the final verdict matrix

Carry forward the r1 positive persistence, restart/reopen, stale save, exact
pin, copy, creator lifetime/recovery, typed variable/layout, viewer isolation,
surface parity and REQ-031 task-seam rows. Reconcile their formerly failing
subclaims with findings-validation.md closure entries. REQ-007/008/009/010 and
the schema/population/mock claims now have source and asserted behavioral
proof. REQ-011's explicit query-count evidence remains FAIL under finding 13;
REQ-030's precise authored Python shapes remain FAIL under finding 15.
No additional acceptance matrix is introduced here.

## Execution limits

The supplied candidate-bound lints log ends exit 0. The task records the
per-finding real integration/browser/SDK assertions and the four-read-cap
pass; prior unchanged shipped-surface proof remains valid. The fresh focused
Service Charts Vitest command did not start tests because pnpm workspace setup
could not open its SQLite store. No setup failure is treated as a finding,
and no fresh Cargo/Postgres/browser pass is claimed. Production/test sources
and HEAD were not changed. Review records contain no links or attribution.
