# Observe SQL

The OpenObserve direction is settled. The page files retain the recorded
agreements and identify missing concrete SQL without reopening that direction.

- [Overview](overview.md)
- [Traces](traces.md)
- [Logs](logs.md)
- [Metrics](metrics.md)
- [Dashboards](dashboards.md)

Counter SQL and executable comparison artifacts remain linked as evidence from
Metrics. Existing cross-page research is in
[observe-sql-revision.md](../../observe-sql-revision.md); it does not override
these page contracts.

## Implementation detail versus decisions

The OpenObserve direction and recorded population/filtering rulings are settled.
A missing literal statement is documentation/verification work; it does not
reopen a product decision. Keep these statuses separate:

| Page | Recorded contract | Remaining work |
|---|---|---|
| Overview | Ten plain reads; root tiles/charts; Service-entry summary; direct selection filters | Distinct-Service count approved; ten-read ceiling recorded in its page file; wiring/native proof remain |
| Traces | Child-span discovery; matching-span charts and root-duration views | Root-list/pagination, batched summary and all three charts, both totals and facet/waterfall/selected-span SQL approved; loading/statement budgets approved; HTTP accounting and native/integrated proof pending |
| Logs | Existing paged list/timeline; per-field facets on open | List/pagination, timeline, detail and Service/severity facet SQL approved; native proof and wiring pending |
| Metrics | SQL retained; controls, histogram resolution and complete page budget approved | Complete SQL drafts assembled; native correctness/EXPLAIN and wiring remain |
| Dashboards | Existing saved query-backed Chart panels; exclude unused StatStrip rewrite | Actual execution owners/bounds recorded; native/integrated proof and approved SQL-owned-time correction remain |

All pages still need production wiring and integrated read-budget evidence.
RUM has separate native SQL proof; it is not proof of Observe queries. No new
review framework, benchmark or vendor topology subsystem is introduced.

## CLOSE-002 source reconciliation

The [CLOSE-002 design](../../closeout-002/README.md) maps live consumers to these
owners and original outcomes. `schemas.ts` currently omits the existing stamped
`subject_kind`, `subject_name`, `subject_version` fields from span/log/metric
filter allowlists. Expose those actual source columns consistently through the
existing typed-filter owner; this does not add a Card picker or another identity
contract. Reuse the existing source schema/authority and bound predicates.

Overview already has nine plain queries, while trace overview/facets and
histogram calculations still contain superseded packing/browser arithmetic.
Replace only actual obsolete callers. `loadObserveOverview` and initial
Observe host loads currently await combined results; section-local error values
alone do not prove independent rendering. Return independent section promises
through the existing load/support machinery. Keep existing request cancellation
and URL population invalidation; closed controls perform no read.

For Traces/Logs, transport accounting follows the existing host split: initial
HTML uses one browser request, population navigation at most one data request
plus one support request, and list-only paging one data request. Each opened
facet adds at most one existing ui-load request. Each analytical SELECT uses
one streamed `/v1/query` request, irrespective of batches. A nonblank WHERE
adds at most one predicate-validation request per source/expression per host
context (one for initial HTML, at most two for navigation plus support); blank
WHERE adds zero. Validation precedes dependent reads and adds one dependency
wave in each context. Apply-WHERE adds its existing validation/action separately.

Data dependencies remain two analytical waves for a nonempty Traces list plus
summary, one for Spans/Logs and independent charts/facets. Opening an exact
waterfall/log/span destination costs its normal bounded detail reads, separately
from the list. Framework hover preload reuses that destination load; it does
not add a second application fetch on click. These are source-derived transport
ceilings for the specified composition, not measured results or zero-cost
authentication claims. Capture existing shell/session, authority/control SQL and
refusal/cancellation paths separately using owner fixtures; do not invent fixed
PostgreSQL counts from the number of UI calls. Metrics/Dashboards retain their
more specific page accounting rather than inheriting this list-page formula.
