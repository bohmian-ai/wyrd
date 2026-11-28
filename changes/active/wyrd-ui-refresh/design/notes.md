# Wyrd UI refresh

Status: exploring

Closeout design resumed 2026-11-27 at the maintainer's request. The original
page design below remains the baseline. The [closeout handoff](closeout-handoff.md)
records prior settled decisions and identifies unapproved drafts; those drafts
are research inputs, not implementation authority.

The requested closeout is exactly three logical tasks, implemented sequentially
in this core worktree, with supplemental implementation detail covering each
page's query sources, SQL and SvelteKit rendering. It must explicitly dispose
of existing branch work and inspect the PR-REVIEWS Oracle/Bifrost fixes and
FIND-8. Discuss each proposed decision and piece of work individually with the
maintainer; record it as agreed only after approval.

Accepted-input query approved (maintainer: "Agree"): keep the execution-ID
lookup of recorded inputs, select the clicked ordinary input by name, do not
rerun extractors, and keep missing evidence honest. Session members retain
their separate approved read.

Maintainer added SvelteKit best practices and hover preloading. The shared
[SQL/loading contract](closeout-001-sql/README.md#sveltekit-loading-and-hover-preloading)
records authenticated route loads, real navigation links, existing framework
hover preloading/reuse, bounded destination reads and no eager per-row fetching.
src/app.html already enables hover preloading; member navigation currently uses
buttons, which need navigation-link wiring to participate. Exact route selection
may load on intentional hover; this refines earlier "on selection" scheduling
without changing query semantics. No production code changed.

Execution detail drift context/history approved (maintainer: "Agree"):
use checkpoint-selected accepted results for both selected execution context
and same-binding history. Keep two statements; history ends at the selected
result finish time, sorts ended_at descending with execution-ID ties and
returns at most 30 executions with recorded requirements. No UI recalculation,
arbitrary time padding or new public result-ID field. Concrete queries are in
[execution detail](closeout-001-sql/verify/execution.md).
No production code changed.

Execution detail session-source summaries approved (maintainer: "Agree"):
when a graph input lists prior verifier executions supplying that input,
replace per-row get_execution calls with one identity-scoped shared execution
summary query, at most 50 IDs per page. Display ID/status/verdict in recorded
source order, preserve missing evidence, and open members through ordinary
execution detail. Larger frozen input lists are paged; evaluation semantics
are unchanged. See [execution detail](closeout-001-sql/verify/execution.md).
No production code changed.

Execution detail metadata simplification approved (maintainer: "Agree"):
completed executions reuse the returned exact Verifier/subject references for
definition and Repository breadcrumb, with no extra input metadata query.
Unfinished executions share one execution_inputs lookup of verifier_card_uid,
subject_kind and subject_name between those consumers, then use the existing
Card UID lookup. No PR metadata dependency, endpoint or cache is introduced.
The SQL is recorded in [execution detail](closeout-001-sql/verify/execution.md).
No production code changed.

Verify overview PR enrichment approved (maintainer: "Agree"): use the flat
GitHub PR metadata table joined on execution ID and Verifier UID only when a
PR field/filter/group is needed; remove execution-input JSON derivation. PR
facet counts use the same plain grouped query as other facets. An active PR
filter applies to list, charts and facets; unfiltered reads avoid the join.
Verification state remains independent of PR metadata. See
[Verify overview](closeout-001-sql/verify/overview.md).
No production code changed. Continue the page-by-page review with execution
detail; its additional proposed reads remain unapproved.

Verify overview independent loading approved (maintainer: "Agree"): list,
each chart and each open facet render separately with local loading/errors;
all sections share the resolved range/filters, obsolete results cannot replace
new selections, and pagination refreshes only the list. Reuse existing
SvelteKit/load/cancellation machinery without additional SQL or endpoints.
See [Verify overview](closeout-001-sql/verify/overview.md).
No production code changed.

Verify overview facet loading approved (maintainer: "Agree"): Status and
Verdict open/load by default; remaining facets load on expansion. A filter
change refreshes rows, both charts and all open facets, invalidates closed
facet results, and retains every active filter whether its facet is open or
closed. Reuse existing loaders; no new endpoint or query shape. Initial budget
is 5 Bifrost reads plus at most one batched Card lookup; all eight open facets
retain the 11-Bifrost ceiling. The PR facet metadata query remains pending.
No production code changed.

Verify overview non-PR facet queries approved (maintainer: "Agree"): one
GROUP BY/count per field with deterministic count/value order, LIMIT 11/show
10, all active filters including the facet's own, and no list pagination.
Keep selected values visible outside the top ten. A filter change refreshes
rows, charts and facet counts together. Scheduling and PR enrichment remain
pending; see [Verify overview](closeout-001-sql/verify/overview.md).
No production code changed.

Verify overview By Verifier chart approved (maintainer: "Agree"): retain the
existing counts/totals/ranked SQL and top-three-plus-Other legend. Rank across
the full filtered range so named series stay consistent between buckets; use
range-start anchoring and the same population as rows/facets, independent of
list pagination. The contract lives in
[Verify overview](closeout-001-sql/verify/overview.md#agreed-by-verifier-chart-query).
The hook's bucket-origin finding identifies the pending production change
already covered by this approved contract; this design pass does not implement
it. The other Observe findings conflict with recorded population/A3 rulings.
No production code changed.

Verify overview Executions chart approved (maintainer: "Agree"): count all
matching executions per time bucket and recorded verdict, with the existing
neutral "no verdict" label. Use the same range and typed predicates as the
list, independent of its pagination; anchor at range start with at most 48
buckets. The agreed SQL lives in
[Verify overview](closeout-001-sql/verify/overview.md#agreed-executions-chart-query).
No production code changed.

Verify overview execution list approved (maintainer: "Agree. Follow our
pagination standards"): list every matching execution under the selected
range/filters, newest first with execution-ID ties, and use the existing shared
cursor pagination instead of growing prefixes. Read 51/show 50; preserve
existing supported sort/null/backward behavior. Record the contract in
[Verify overview](closeout-001-sql/verify/overview.md). Other proposed overview
changes remain pending; no production implementation is authorized here.

SQL document organization (maintainer request):
[closeout-001-sql/README.md](closeout-001-sql/README.md) is the canonical index,
with one section folder and one file per reviewed page. Agreed SQL and pending
proposals are distinguished in each page. The former combined Verify document
is a redirect; Observe per-page research has moved into this structure. Cards
and Home remain pending review; no missing queries have been invented.

Current focus (maintainer update): define the concrete UI query design before
writing closeout tasks, reviewed page by page. Observe follows the settled
OpenObserve direction and must not be redesigned again. The active research
covers Verify overview, execution detail and PR detail in
[the page SQL index](closeout-001-sql/README.md), preserving previously approved/implemented work
and identifying the remaining simplifications. The
[foundation decision inventory](closeout.md#close-001-focused-decision-status-2026-11-27)
remains the record for CLOSE-001; the three-task sequence is unchanged.

Approved closeout grouping and order (maintainer, 2026-11-27):

1. Storage and server foundations: inspect and retain the necessary PR-REVIEWS
   Oracle/Bifrost fixes, resolve FIND-8, and establish server reads needed by pages.
2. Observe and verification: simplify SQL and SvelteKit loading/rendering while
   preserving the approved mocks.
3. Cards, Home and settings: simplify remaining pages, then perform integrated
   verification and the mock walkthrough.

This approves grouping and sequence; individual implementation decisions remain
subject to the one-at-a-time discussion above.

FIND-8 disposition (maintainer, 2026-11-27): drop the dedicated PR-history
acknowledgment column, partial index, recovery scanner, backfill and associated
proof requirements. This supersedes the earlier approval of that recovery
flow. Preserve existing queued-execution guarantees and remove compensating
Scribe waits inside admission transactions. Ordinary pre-Scribe recording loss
does not justify a special completeness guarantee for PR history; missing or
incomplete evidence must be represented honestly. See
[closeout.md](closeout.md#find-8-dedicated-history-recovery-dropped-2026-11-27).
The maintainer confirmed nothing has shipped; there is no deployed PR data
requiring a historical upgrade/backfill.

Maintainer clarification, 2026-11-27: PR metadata belongs to the GitHub owner
and is recorded asynchronously in Bifrost for the UI. PRs trigger ordinary
queued verifier admission; no verifier-pipeline stage waits for PR metadata
recording, publication, visibility or recovery. Remove the branch's
generation-history ACK prerequisite, preserving ordinary queue guarantees.
The detailed boundary is recorded in closeout.md.

Explicit maintainer boundary: the verification engine is its own independent
entity and is not coupled to PRs. PRs are one of several Verifier triggers.
The GitHub integration owns PR semantics and uses ordinary queued admission;
the engine does not own PR-specific orchestration, history state, recording
prerequisites or recovery responsibilities. UI correlation by execution ID
does not introduce an engine dependency.

PR row model (maintainer: "yes", 2026-11-27): pull_request_reviews stores
one plain row per PR-triggered verifier execution, with PR identity, review
generation, verifier_card_uid and execution_id. The PR UI finds the latest
review rows, then uses those IDs for ordinary verification reads. No nested
member arrays or PR-specific verification logic. This supersedes the previously
unsettled representation; remaining fields/keys/admission cases must be
reconciled with the existing owner without silently adding requirements.

CLOSE-001 follow-up (maintainer): agreed selective branch salvage, requested
its exact list, and agreed reuse of ordinary verification reads with context.
[PR-REVIEWS disposition and reader context](closeout-001-disposition.md)
now identifies all 12 committed references and the dirty FIND-8 exclusions.
Inspection confirms the core already has Bifrost query, the shared execution
population and execution/detail readers. PR pages will obtain IDs from the
flat metadata rows, then use a bounded verification set read; opening an
execution remains ordinary execution inspection. No new verifier read API is
needed for this model. The PR page SQL and composition remain CLOSE-002.
No production code, branch or worktree was modified for this design update.

CLOSE-001 disposition approved (maintainer: "agree"): the presented
keep/adapt/exclude/defer list in closeout-001-disposition.md and reuse of
existing verification reads are agreed. Keep the retained Oracle/storage/access
behavior, adapt the metadata writer to flat rows, exclude FIND-8 and packed
page assembly, and leave PR page composition to CLOSE-002. The remaining
CLOSE-001 design detail is the complete flat-row column/key contract; this
approval does not authorize a wholesale merge or production implementation.

CLOSE-001 ordering agreed (maintainer: "agree"): no member_position column.
Select the latest review by its recorded timestamp and display its independent
Verifiers in stable name order, with existing execution identities for ties.
The agent's binding-order ordinal proposal is withdrawn. This resolves the
row-schema question; the page queries implementing the ordering belong to
CLOSE-002. The earlier conditional willingness was not treated as approval.

CLOSE-001 final schema proposed: [flat PR row contract](closeout-001-schema.md)
records all 18 authored fields, unchanged shared/managed columns, nullability,
logical row identity, daily partitions, five sort keys and fourteen creation
Bloom defaults. It preserves existing generation metadata and exact CardRefs,
promotes individual member data and scalar verifier_card_uid, and introduces
neither a member array nor member_position. Existing admission records provide
required execution/Verifier IDs for refused members too. This is proposed for
approval, not an implemented table or approved PR-page query.

CLOSE-001 admission_cause mapping agreed (maintainer: "ok. i agree"):
retain the existing GitHub trigger assignment, frozen in admission pins and
copied by the PR metadata writer. Webhook causes retain their action spelling;
edited qualifies for a base change, and an explicit Wyrd request uses
fresh_review. No cause inference or verification-engine logic is added.

CLOSE-001 standards clarification requested: the maintainer rejected the
shorthand "readable queries, fixed budget ceilings, existing test machinery
and no endless review loops" as ambiguous. The concrete proposed replacement
in [closeout.md](closeout.md#close-001-standards-wording--clarification-proposed-for-approval)
defines built-in SQL boundaries, budget ceilings/evidence, existing test owners
and contract-based review with a stop after two FIX_REQUIRED verdicts. It names
the AGENTS/plan/packet edits, leaves shared skills/hooks untouched, and limits
CLOSE-001 acceptance to storage/server owners. This clarification is proposed,
not silently approved or implemented.

Query-analysis reset (maintainer, 2026-11-27): redo the entire query analysis.
Queries must be simple and readable. Nesting is earned only by demonstrated
need; it is not the default for assembling UI data. Start from each page's
journey and existing read owners. Verifier history uses filtered, time-bounded,
paged verification reads; execution detail uses Verifier/execution identities.
Repository/PR reads identify the PR and linked executions, then use ordinary
verification reads. The agent's proposed nested `frozen_members` read model,
UNNEST-based PR assembly and packed query recommendations are withdrawn and
unapproved. The revised analysis must distinguish existing necessary semantics
from optional machinery and present every proposed detail individually.

Verify query research resumed at the maintainer's request:
[Verify page contracts](closeout-001-sql/verify/README.md). Current owners confirm
that overview facets/charts already share the approved execution source and
completed details already load latest accepted outcomes without eager history.
Remaining proposals are keyset host pagination instead of growing prefixes,
open-facet/independent support loading, removal of session-member per-row reads,
shared identity metadata and correct drift result selection. PR queries read
flat metadata, a bounded execution summary set and selected requirement data;
no new verifier API or result projection table. New behavior remains proposed.
The local backend probe returned transport down; no new runtime proof is
claimed and no production code changed.

Verify query remediation (approved for implementation by the maintainer,
2026-11-27): reuse the existing `execution_inputs`, `execution_events` and
`results` tables. `schemas.ts::EXECUTIONS` now reduces lifecycle status and
checkpoint-selected result ID in one event aggregation. Direct execution status,
selected-result semantics and the existing one-hour supporting lookback remain
unchanged; this work does not establish that padding as a new guarantee.

`observe.ts::executionFacetQuery` counts each facet separately with ordinary
`GROUP BY`, deterministic count/value ordering and `LIMIT 11`.
`executionsBy` reads each chart separately; only the Verifier chart ranks and
folds series to preserve the existing top-three-plus-other legend. The packed
six-stage discovery query and its tagged-row decoder are removed. All reads
reuse `SIGNALS.executions`, the same resolved input-recorded time window and
the same typed predicates. Pagination remains confined to the list; its existing
50-row increments and 500-row cap are unchanged. The WHERE display remains a
read-only projection of selected filters. The maintainer's two separate chart
panels are preserved.

Read budget for the eight-facet Verify page: 11 Bifrost statements (one list,
eight facets, two charts), followed by at most one batched Card lookup for
Verifier names. No per-row reads. Initial rendering uses one page request and
concurrent population reads, then the name lookup. Client filter navigation
uses the page data request for rows, then `verify/support` for charts/facets and
names under that exact resolved range; changing filters resets the list.
The statement budget is pinned at 1 and 50 returned execution rows in
`ui-pages.test.ts`. Repository/PR pages and the verification engine are outside
this bounded implementation.

Verification, 2026-11-27: `mise run ui:check` passed (196 tests; no Svelte or
TypeScript diagnostics); `mise run codegen:check` and `git diff --check` passed.
The focused real-server test passed with repository Postgres:
`mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 WYRD_LOG=warn pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts -t 'Verify lists executions with and without a recorded result'`.
It covers unfinished/cancelled/completed executions, selected outcomes,
pagination, combined filters, chart/facet counts, top-series folding,
tenant isolation, permission denial and supported hosts. The previous packed
read's batch-count assertion was updated from three to five for the independently
requested panels; authorization assertions remain intact. Live browser-session
HTTP reads of `/t/dev/verify` and filtered `/verify/support` returned 200.
Real Bifrost reads counted 830 executions across both charts and relevant
facets; filtering to failed verdicts produced 50 matching executions and counts.

Execution-detail follow-up (maintainer, 2026-11-27): return the latest
checkpoint-selected result through the existing execution read. The proposed
`include_invocations` API flag is withdrawn. No server, schema or SDK extension
is needed. For a completed result with a readable definition, initial loading
now requests only execution status/result and its exact Verifier Card; step
attempts are read when a step or history page is selected. Unfinished work
and navigation without a readable definition retain their existing progress
reads. Completed details, publication contents and other selected context stay
on demand. The supplied execution was verified as completed/passed with two
requirements and no initial invocation-history request. `mise run ui:check`
passed (196 tests, no type diagnostics). The focused real-server Verify test
above was rerun and passed, including the new Node/MCP checks that opening a
completed execution returns its selected result and exact subject using only
the execution read and Verifier definition lookup. `git diff --check` passed.

Backend research, 2026-11-25: [implementation proposal](backend.md) traces
current Scribe acceptance/outbox, completed-object inventory, Gateway capture
and accounting, platform telemetry and Oracle Explain. It distinguishes existing
behavior from the proposed extensions. The current decision record identifies
the maintainer-agreed choices. This supplements the approved
page mocks; no production implementation was performed.
The current [usage proposal](usage.md) moves calculation and aggregation to
background staging/publication, replacing per-request usage-fence metadata
and per-request usage history. It explicitly identifies indirect resource
pressure and delayed freshness; latency has not been measured.

## Problem

- The remaining initial UI is incomplete. Home is a signed-in placeholder;
  Query has SQL inspection and rerun but not the agreed analytics workbench;
  Service, Model and Data use the shared Card facts/relationships page.
- Observe Overview is a disabled placeholder. GenAI is an obsolete disabled
  tab to delete, not a page to implement.
- Tenant Gateway, ingress Usage and platform Performance need complete designs
  and implementation connected to their server-owned sources.

## Desired outcome

User-expanded scope, 2026-11-24: finish the remainder of the initial UI:
Home, Service, Model, Data and Query; Observe Overview and deletion of the
obsolete Observe GenAI tab; tenant-admin LLM Gateway (usage, cost,
controls, linked to Secrets); tenant-admin Usage tracking tenant ingress for
self-hosted operation and SaaS charging per GB; and a platform-admin performance
monitoring dashboard over existing Prometheus metrics and tracing for memory,
verification, Bifrost and Gateway. This is UI work, not an optimization project.
PR #244 and its admin UI refactor are integrated in the current baseline; see
Merged-main reconciliation below for production owners.

User clarification: implement the entire remainder of the initial UI. Nothing
is gated. Earlier packet exclusions based on unshipped prerequisites do not
defer delivery: identify and implement the necessary server/contract support
with its UI consumer. This includes previously deferred initial UI capabilities
such as Service charts and applicable Change Request regions. Reconcile older
packet/spec wording during handoff; it is not grounds to leave these unfinished.

The existing page designs remain the agreed visual direction in both modes,
on brand tokens only, with every displayed fact sourced from Wyrd and Bifrost
contracts. See [mock/README.md](mock/README.md). Gateway, Usage/Billing and
Performance now have mock pages approved by the maintainer. SaaS billing,
commercial allowances, tier caps and payment/invoice presentation belong to
`wyrd-enterprise`; the shared core owns generic usage accounting and the
self-hosted consumption view.

The maintainer requested Claude Code with Opus 5.5 to add
Usage/Billing, LLM Gateway and platform Performance pages to the existing mock,
following `wyrd-ui` and integrating PR 244's tenant/platform administration.
The maintainer subsequently approved these page designs and requested that the
mock be retained in `wyrd-enterprise` alongside its updated shared codebase.

## Current source inspection

Inspected the current worktree after the maintainer challenged the earlier
review. This is source evidence, not a live browser verification.

| Surface | Current implementation |
|---|---|
| Observe navigation | `observe/+layout.svelte` has disabled Overview and GenAI spans. Implement Overview; delete GenAI. |
| Observe Logs/Metrics/Traces | Implemented. `observe/+layout.server.ts` validates/resolves one range, dispatches list/metric reads, and loads support. `server/support.ts` composes trace overview, log timeline, facets and metric discovery. `observe-host.ts` defaults to last hour and normalizes absent absolute bounds to undefined. |
| Home | Tenant `+page.svelte` shows tenant and signed-in identity only. |
| Query | Existing `query/+page.svelte` displays supplied SQL/binds, reruns it, supports client cancellation and renders results. Extend this into the agreed workbench. |
| Card detail | Specialized Prompt/Verifier content exists; Agent loads exact referenced Prompts. Service/Model/Data use the shared facts/relationships path. Do not describe Agent as having no specialized content. |

The earlier Logs/Metrics errors, Card blob errors and Verify/execution design
deltas came from the inherited notes, not current verification. Those claims
are withdrawn as a current defect inventory. Any remaining discrepancy needs
current source/design comparison or a live reproduction before being called a bug.

## Proposed implementation

The mock is the approved look for these pages. Older task references below
identify related work, not exclusions or a second completion boundary. This
packet records the complete current design; reconcile overlapping task ownership
when preparing its specification and plan.

| Mock route | Owner task | Source |
|---|---|---|
| `#/home` | TASK-011 | `mock/src/pages/Home.svelte` |
| `#/service`, `#/service/charts` | TASK-010 | `Service.svelte`, `ServiceCharts.svelte` |
| `#/data`, `#/model` | TASK-008 | `Data.svelte`, `Model.svelte` |
| `#/query` | TASK-006 | `Query.svelte`, `query-examples.js` |

Home, Service, Service charts, Data and Model are the canvas boards with every
colour mapped to a token and the Data/Model hero gradient dropped.

### Administration mock additions

Approved routes in the existing preview:

- `#/settings/usage`: period selection, daily ingress chart/table, source
  breakdown, exact bytes and CSV export; retained physical storage and
  compression reported separately. Self-hosted has no commercial allowance or
  payment presentation; SaaS adds the enterprise allowance/policy summary.
- `#/settings/billing`: SaaS estimate, invoices and payment reference views;
  billing-denied and self-hosted states. Prices, plan terms and periods are
  illustrative fixtures, not a newly approved commercial catalog.
- `#/settings/gateway`: Overview, Deployments, Controls and Pricing; local
  form validation/save previews, unknown and conditional prices, tenant
  overrides, and catalog freshness. Deployments link to the Secrets reference
  at `#/settings/secrets`, which links back to their Gateway bindings.
- `#/platform/performance`: Overview, Memory, Verification, Bifrost and
  Gateway with range/replica selection and platform-scoped trace references.
  Stale, unconfigured and denied backend states are separately reviewable.

The new pages extend PR 244's tenant Settings section list and platform left
rail. Platform pages carry their own operator identity, not tenant identity.
Unreproduced PR 244 pages are explicitly marked reference destinations, not
reimplemented production pages. The mock's query-string preview controls select
deployment, reader authority, commercial policy and source freshness; the hash
holds page selection. See the README for complete controls and route examples.

All data is local sample data. Forms exercise a proposed interaction without
writing credentials, policies, invoices or telemetry to any service. The
implementation needs actual server-owned accounting, policy/pricing, billing
and telemetry reads; the mock does not establish those contracts exist.

Mock verification: implemented through the requested Claude Code CLI using
`claude-opus-5-5`; parent review corrected PR 244 shell fidelity, coherent
per-replica sample totals, Gateway-specific metric sources and hard-cap
fixtures. The mock builds. `selfcheck.mjs --shots` passes 11 existing canvas
routes in both modes, 128 admin page checks (32 cases × both modes × 390px and
1440px), and four interaction journeys. Assertions cover billing visibility,
local edits and validation, unknown prices, source freshness, platform scope,
shell collapse/theme, ingress caps in the SaaS sample, and chart/table values.
Desktop and narrow screenshots were visually inspected. The build reports two
existing accessibility warnings on the unchanged Query resize separator; new
admin components compile without warnings. Production UI tests were not run:
that edit changed the design preview only. PR #244 was subsequently merged; see
the baseline reconciliation below.

### Query

An analytics workspace (Snowflake worksheets, BigQuery console, Beekeeper
Studio as references), on the brand's panels and tokens:

- **Schema browser** (left, 296px): `bifrost.*` namespaces → tables with
  column counts → columns as name plus Arrow type in muted text
  (`FixedSizeBinary` shortened to `Binary`; the full type is the title). A
  table's own fields and the 7-column Wyrd envelope list separately. The table
  the SQL reads is highlighted. Filter box; Examples below. Reads the existing
  `GET /bifrost/tables` endpoints.
- **Header**: time range (binds `$1`/`$2`), Limit (`max_rows`), Copy SQL, Run.
- **SQL panel**: highlighted editor on `--surface`/`--text` in both modes
  (keywords and binds in `--declare`; strings and numbers in code colours on
  the dark field only); a binds strip; a bottom handle resizes it by drag or
  ArrowUp/ArrowDown (`role="separator"`).
- **Results / Chart / Details** tabs over one `BoundedQueryResult`, with the
  terminal status, row count, query class, `max_rows` and CSV. History shows
  disabled.
  - Results: headings with name and Arrow type, row numbers, right-aligned
    formatted numbers, 1px column rules, muted `NULL`, heading sort in the page
    (as `RecordTable` already sorts authored SQL), footer with rows, columns and
    order.
  - Chart: the package `Chart` plus a builder that edits only
    `ChartInputSchema` fields (type, x, y, series, unit, title).
  - Details: the terminal frame and `source_completion`, the `bifrost.query`
    request fields, the same read from the CLI, and the columns.

Proposed for the build: extend `RecordTable`'s authored-SQL mode with the
Results treatment above rather than adding a second table component, so
Observe's SQL lists and Query share one grid.

## Constraints and non-goals

- `brand/DESIGN.md` applies. The mock imports the package's `theme.css` and
  nothing else.
- The server owns meaning. Facts come from their actual owners: Cards,
  Bifrost, durable usage accounting, Gateway policy/pricing and platform
  telemetry. Charts plot returned data rather than inventing domain meaning.
- No inherited gating exclusions. Deliver required contracts alongside the
  initial UI that consumes them. Do not add speculative features merely to
  make a page look complete; settle actual initial UI scope from the designs.

## Decisions and alternatives

- User, 2026-11-24: expanded completion scope and PR 244 integration prerequisite
  as recorded in Desired outcome. Recommendations below are not user decisions.
- User approval: all new Usage/Billing, Gateway, Secrets integration and platform
  Performance mock pages are accepted, including their desktop/narrow and
  light/dark layouts and demonstrated interactions. SaaS billing and tier caps
  belong exclusively to `wyrd-enterprise`. Sample commercial prices remain
  illustrative, not an approved pricing catalog. Keep all enterprise change
  packets and local design work when updating its codebase and copying the mock.
- User clarification: any ingress counts because Wyrd stores it, including
  Bifrost and object-storage intake. Reads and transformations of the same data
  (memtable → staging → published) must not count again. User subsequently
  agreed to uncompressed accepted ingress, opaque uploads at finalized file
  length, separate retained-storage reporting and retry deduplication.
- User clarification: self-hosted Usage has no commercial caps. SaaS tier caps
  are a wyrd-enterprise implementation; do not add cap enforcement to this UI
  packet. Existing resource safety limits and Gateway governance are separate.
- User agrees with the proposed Gateway administration direction and asks how
  pricing stays current, specifically naming pydantic/genai-prices.
- User subsequently agreed to the pricing recommendation: server-background
  hourly genai-prices refresh, last-good snapshot, tenant overrides, immutable
  per-call price version, source/freshness display and correct conditional rates.
- User: implement Observe Overview, delete the obsolete Observe GenAI tab,
  and implement the entire remainder of the initial UI without gates.
- User clarification: Performance is a platform-admin monitoring dashboard
  using existing metrics/tracing. No new throughput/SLO targets or optimization
  initiative are required to define this UI's purpose.
- User, 2026-11-24: aligned with the UI in the mock.
- User: Query is an analytics workspace, not the canvas port, and every field
  it shows comes from an existing contract. Card uid links and correlation tags
  in Query were rejected as overkill.
- User: the editor must not be dark in light mode; a type legend of symbols was
  rejected because readers cannot decode it.
- User: "Open in Query" must not appear where it leads nowhere. Done in
  `packages/ui`: `Chart` and `RecordTable` draw it only when the host passes
  `onaction`; `components.json` and `ui-library.test.ts` updated;
  earlier notes record `mise run ui:check` passing. Recorded implementation
  commit: `b80c67cb6`. This review did not rerun that verification.
- Rejected: a separate page system that restyles every page.

## Standards conflicts

- `brand/DESIGN.md` (Color semantics): "Code blocks sit on the dark panel
  field in both modes." The Query editor is a work surface, not a code block,
  so it follows the page surface. Disposition: revised. DESIGN.md (Tokens &
  modes) now says an editor is a work surface on `--surface`/`--text` in both
  modes.

## Open questions

No remaining material product or architecture decisions. The maintainer agreed
[decisions 1–6](decision-recommendations.md), including customer ownership of RUM
consent and retention policy. Equivalent helper placement, SDK API spelling and
private factoring remain implementation-owned. The spec must record the agreed
contracts, bounds and failure behavior without reopening those choices.

## Merged-main reconciliation — 2026-11-25

Baseline: worktree merge `24b19868e` includes OSS main `57665045e3`, the merge of
PR #244. Its integration prerequisite is complete. This section and the agreed
[decision record](decision-recommendations.md) supersede historical pending-work
and awaiting-agreement wording in the research supplements.

- Reuse `crates/wyrd/wyrd-server/wyrd-ui/src/lib/Shell.svelte`, `Icon.svelte`,
  `icons.ts` and `console.css`. Tenant and platform layouts already compose the
  shared shell. Add destinations to those existing owners; do not port the
  mock's administration shell into production or rebuild completed admin pages.
- Add tenant Usage and Gateway under `src/routes/t/[tenantKey]/settings/(admin)/`
  and extend that group's section list. The route group is filesystem-only:
  public paths remain `/t/{tenantKey}/settings/usage` and `/settings/gateway`.
  Personal account stays outside the admin section list. Enterprise adds its
  Billing integration in its own repo; core consumption remains uncapped.
- Reuse `src/lib/server/admin.ts` (`signedIn`, `read`, `call`, `act`) and the
  current Rust-backed browser session for tenant admin reads/actions. Rust
  permissions authorize each operation; section visibility and admin labels
  confer no authority. Refusals retain the shared safe-problem behavior.
- Settings Secrets is now implemented at `settings/(admin)/secrets`. It already
  projects provider, Operator, company SSO and issuer owners without reading
  secret values, with owner-specific replacement, revoke and renewal behavior.
  Gateway links by existing provider credential identity and extends only missing
  binding/context presentation. No replacement credential store or parallel CRUD.
- Add Performance to `src/routes/platform/ui/+layout.svelte` and implement its
  route under `/platform/ui/performance`. Reuse its platform browser session and
  shared shell. PlatformCaller/PlatformAuthorization remain the server owners;
  the existing fresh-proof prompt for destructive changes is not an additional
  requirement for telemetry reads. The agreed new telemetry permission and
  narrow SYSTEM_OWNER diagnostic-storage extension are still work to implement.
- Main's Scribe change disarms an expired collection deadline while dispatch is
  held; reuse that group-commit scheduler unchanged. It creates no reason to add
  request-time accounting or a second usage commit path. Main's Oracle change
  installs distributed planner settings before logical optimization; profile the
  resulting actual executed plan, preserving the one-execution requirement.
- PR #244 also enriches the current-user profile and Role views. Consume their
  typed projections where needed; do not infer data access from display names,
  email, role descriptions or membership counts. Saved analytics still requires
  its agreed definition/source authorization and new durable resources.

Verification of the merge: `mise run ui:check` passed with zero Svelte diagnostic
errors/warnings and 123 tests. The existing mock builds and its complete selfcheck
passes, including admin/Observe and responsive journeys. These checks verify the
merged baseline and mock; proposed usage, profiles, RUM, saved analytics and
platform telemetry are not thereby implemented. All pre-merge design/mock files
were restored byte-for-byte. No new maintainer decision arose from this diff.

## Evidence from this design review

- [PR 244](https://github.com/bohmian-ai/wyrd/pull/244) was open/draft at
  inspection, head `9a5e481fc73021738b522de22ca79980651e9d90`. Its remote tree
  contains the tenant Settings `(admin)` layout with People, Service accounts,
  Roles, Sign-in, Secrets and Integrations, plus separate platform UI. The
  Secrets server load composes provider, Operator, OIDC and issuer inventories;
  provider actions already create/replace/revoke gateway keys and renew their
  encryption. Reuse that flow rather than build a second credential store.
  The local TASK-002 ref was older, so the remote head supplied this evidence.
  No merge, rebase or branch switch was performed during design review.
- Local enterprise research: `wyrd-enterprise/architecture/enterprise-design.md`
  assigns generic usage accounting to core and commercial pricing/billing to
  enterprise. Its `changes/active/enterprise-readiness/design/notes.md`, §5,
  proposes durable ingestion facts and explicitly leaves canonical bytes,
  generated evidence and upload treatment unresolved. This is design evidence,
  not an implemented meter or authority for a precise charging definition.
  Those enterprise files were read only; their existing local edits were kept.
- [Bifrost telemetry](../../../../architecture/bifrost-design.md#telemetry)
  says process counters reset and are not exact durable accounting. Scribe's
  memtable byte counter measures retained Arrow bytes and replay counts again
  in a new process. It is unsuitable as a billable-ingress ledger. Metric labels
  also exclude tenant IDs and other high-cardinality identities; tenant Usage
  therefore needs authorized durable summaries rather than per-tenant scrape
  labels. Shared resource accounting measures retained memory, not ingestion.
- Existing `GatewayGovernancePolicy`, `GatewayLimit`, `GatewayBudget` and
  `ProviderDeployment` contracts and `wyrd-gateway/src/pricing.rs` establish
  reusable policy/pricing owners. Unknown pricing/usage yields unknown cost.
  UI control details must be revalidated against the integrated PR baseline.
- External research: [CloudWatch pricing](https://aws.amazon.com/cloudwatch/pricing/)
  explicitly measures OTLP ingress using uncompressed payload bytes and
  separately illustrates compressed archive storage. This supports charging
  uncompressed ingress as a common model, not a universal metering standard.
  Compression improves the storage component of margin; it does not by itself
  establish total service profitability.
- [genai-prices](https://github.com/pydantic/genai-prices) publishes versioned
  JSON pricing data and a Rust crate; supports historical and conditional prices;
  and describes prices as indicative estimates. Its release notes document
  automated provider-source imports. This establishes a candidate source, not
  correctness of a Wyrd integration or a guarantee of provider invoice parity.
- The inherited live bug table was removed after current source inspection:
  its claims were not reproduced here and must not be presented as current facts.
  No browser checks, production tests or performance experiments were run.
  Shared memory search supplied preferences but no additional packet decisions.

## Handoff

Gateway metric recommendations agreed, 2026-11-25: reuse gateway.calls with
mandatory non-content metadata, bounded call timings/attempt summaries,
authenticated policy refusals, provider-supported usage detail, unknown-price
handling and recording health. Tenant-dimensional analytics use authorized
Bifrost queries; fleet Prometheus retains closed labels. See the
[Gateway design](gateway-performance-query.md#2-gateway-metrics-and-litellm-research).

Operator trace extension agreed, 2026-11-25: preserve existing ServerSampler
and OperatorExport/TenantExport separation. Extend the operator branch with
the private local Bifrost destination and platform-authorized reads, using
the one existing process ScribeOutbox. No separate platform outbox or new
sampling/traffic-separation pipeline. See [platform-performance.md](platform-performance.md).

Full platform recommendation, 2026-11-25: [platform-performance.md](platform-performance.md)
is the current complete recommendation for Performance and private server
traces. It maps existing instrumentation/collector/sampling/Scribe/storage/auth/
viewer owners to reuse, extensions and new adapters, and specifies configuration,
privacy, owner/permission/API contracts, retention, bounds and overload behavior.
Its material choices are agreed in the current decision record. No
production changes, authority revisions or runtime measurements were made for
that research. The maintainer subsequently agreed its material choices; see the
current decision record.

Platform privacy requirement: the platform admin needs system performance and
wyrd-server diagnostic traces while preserving tenant privacy. Use a trusted,
allowlisted server-span projection before platform storage, not a service-name
filter over customer traces. See the [privacy boundary](platform-performance.md#privacy-contract-one-authoritative-projection).

Gateway/Performance/Query discussion, 2026-11-25: the maintainer agrees to
mandatory non-content Gateway usage/cost metadata independent of payload
capture and to the platform Performance metrics proposal. They require native
platform trace browsing when Wyrd self-collects and a Snowflake-style Query
Profile graph, not merely Explain text. See [follow-up research](gateway-performance-query.md)
for LiteLLM metric coverage, current collector/platform boundaries and actual
executed operator/stage profile support. External trace links and text-only
Explain are superseded as the primary designs for those journeys.

Usage agreement, 2026-11-25: the maintainer accepts the background staging/
publication approach and its delayed visibility, including up to 60 seconds
of healthy projector delay. Show freshness/provisional totals; add no usage
calculation, lock, commit or acknowledgement dependency to incoming writes.
Background resource contention remains a verification concern, not evidence
of a measured latency result. See [usage.md](usage.md).
The maintainer also agrees to exclude usage-table generations before accounting
to prevent recursion, and requires object ingress to reuse
`bifrost.storage.objects` through the same Scribe/memtable/background collection
path. Reuse inventory completion facts rather than a second per-object usage
event or separate collector; preserve stable completion identity across retries
and reconciliation.

Status remains exploring. Ingress/pricing direction and full initial UI scope
are agreed. The [backend proposal](backend.md) recommends recoverable usage
summaries calculated during background staging/publication and projected
through Scribe into an hourly aggregate table; reuse of Gateway
calls with metadata independent of content capture; a platform-authorized
Prometheus-compatible history API; native platform server-trace collection;
and an executed Query Profile graph backed by Oracle/DataFusion metrics.
Agree the canonical byte definition and durable projection mechanics,
Gateway metric fields, the platform telemetry owner/read contract and the
structured executed-profile contract. Pricing activation remains open. The Observe Overview mock now exists; its
composition and the saved-analytics/RUM recommendations await agreement. Finish
the remaining page designs. Incorporate PR 244 before
implementation and revalidate affected owners. Ready for `$wyrd-spec` only when
these material decisions are resolved; do not infer approval from proposals.


## Observe, saved analytics and RUM follow-up — 2026-11-25

See [Observe/RUM/shared analytics research](observe-rum-dashboards.md) for the
source inventory, conventional-platform research and implementation proposal.
Reuse the existing ChartInputSchema and WyrdView renderer/layout, adding one
server-owned saved-query/chart/dashboard resource family. These are ordinary
tenant resources, not new Card kinds. The maintainer agrees with reuse and asks
to settle ownership. The recommendation separates durable tenant ownership,
creator provenance, Service association and definition sharing. Custom Observe
resources start creator-private and can be explicitly shared; Service-associated
workspace charts follow Service authority. Those access defaults and inheritance
remain recommendations, not recorded approval. Resource deletion must not
cascade from creator account deletion. Data reads always use viewer authority.

The requested Observe Overview is implemented in the existing source-of-truth
[Svelte mock](mock/README.md), not a separate application. Claude Code ran with
`claude-opus-5-5` and extended `mock/src/App.svelte`, the shared admin shell and
`mock/src/observe/`. Preview: `http://127.0.0.1:4175/#/observe`. It includes shared
range/environment/Service filters, root-span traffic/error/latency, Service
breakdown, recent failures, signal coverage and populated/empty/partial/error/
unauthorized states. No GenAI tab. Logs/Metrics/Traces destinations are labelled
references to existing production pages; latency pooling in fixtures is an
illustrative approximation, not the production aggregation contract.

Mock verification passed: build; 11 canvas pages in two modes; 164 admin/Observe
checks across 41 cases, two modes and two widths; existing journeys and Observe
journeys in all four mode/width combinations. Screenshots were inspected at
1440 and 390 widths, including desktop dark and mobile light. Existing Query
accessibility warnings remain; the new Observe files emitted none. No production
backend/UI or enterprise implementation was changed. RUM and saved-resource
APIs remain proposals. No spec/plan approval is inferred.


RUM direction agreed, 2026-11-25: deliver the complete developer journey, not
only an ingestion endpoint. Add a browser-safe framework-independent SDK,
application setup, relay-first authenticated collection, typed validated and
bounded events, tenant Bifrost storage through existing Scribe, session/error/
performance views and backend trace correlation. Include installation and
collection diagnostics plus source-map upload/readable stacks. Reuse shared
analytics/chart/dashboard owners. Session Replay is a separate scope decision;
mobile RUM and direct public ingestion are not part of this agreement. Precise
schemas, sampling/retention/batch bounds and source-map storage/access mechanics
still need contract detail; this agreement does not approve arbitrary values or
finalize the whole UI packet. See the [agreed RUM direction](observe-rum-dashboards.md#agreed-rum-direction-browser-execution-evidence).


Service mock layout correction, 2026-11-25: at the maintainer's request Claude
Code Opus 5.5 (`claude-opus-5-5`) repaired the existing packet's Service and
ServiceCharts layouts. The fixed-width non-wrapping editor had squeezed chart
cards to 131px at 1000px viewport and 121px at 768px. Chart grids now preserve
readable widths; the editor wraps below the charts on narrower screens; headers,
legends and actions wrap. Service signals reflow and dense diagrams/tables scroll
inside labelled regions instead of widening the page. No production code or
chart semantics changed. Build and full mock selfcheck passed, including focused
Service layout checks at 1440/1000/768/390 in both modes. Dark 768 and light 390
editor screenshots were independently inspected. Editor close remains the mock's
existing static reference control; this change repairs layout only. Preview:
`http://127.0.0.1:4175/#/service/charts`.


Remaining mock responsive corrections, 2026-11-25: Claude Code Opus 5.5 fixed
Service component badge bleed, mobile Home and mobile Query in the existing
source-of-truth mock. These specific defects originate in mock-authored markup
and local layout rules, not imported production Chart/theme components. Current
production Home is a heading/paragraph, Query has no mock schema/editor split,
and Card detail has no mock component diagram. Production mobile behavior was
not browser-tested here and is not inferred from mock screenshots.

Service leaf nodes now retain a 220px minimum track and wrap badge rows. Below
900px Home stacks action work before summaries, and Query exposes schema/examples
through a keyboard-operable disclosure while SQL/results occupy full width.
Wide tables/code scroll inside their work regions. Desktop design is preserved.
Build and full mock selfcheck passed after final edits; added checks exercise
1440/1000/768/390/320 widths in both modes, badge containment, readable actions,
Query disclosure keyboard/filter behavior and desktop schema visibility. Final
Query dark 390, Home light 390 and Service node light 320 screenshots were
independently inspected. Existing mock accessibility warnings remain. Production
code was unchanged. Preview routes remain `#/home`, `#/query` and `#/service`.


## Current readiness and parallel execution recommendation — 2026-11-25

This checkpoint supersedes stale open-question wording above where later
agreement has settled the direction. No initial UI is gated. Usage background
aggregation/shared object inventory, Gateway metadata independent of capture,
existing operator tracing extension, executed Query Profile, reusable analytics
and complete browser RUM direction are established. Detailed proposals are not
an approved production spec. The packet still contains design/mock work only.

Decisions 1–6 in [the current decision record](decision-recommendations.md) are
settled. PR #244 is integrated and its affected owners are recorded above.

Execution recommendation: freeze canonical wire/auth/revision/meter contracts
and migrations in a shared foundation. Then plan isolated worktrees/tasks with
one owner per file set for Home/Service/Model/Data and Observe wiring; saved
analytics/dashboards; usage; Gateway/Secrets; platform metrics/private traces;
executed Query Profile; browser RUM/developer tooling; and enterprise billing.
Frontend/backend work can overlap against frozen contracts. Dashboard integration
depends on saved analytics; enterprise billing consumes the core meter contract.
SDK, ingest and source maps can separate after the RUM application/event/release
contract lands. Shared shell, auth, spec and migrations need explicit ownership
and integration order. These are planning dependencies, not scope exclusions.

Review and merge dependency-complete tasks incrementally, then run connected
SDK/HTTP/MCP tenant-isolation/recovery journeys and visual comparisons against
the corrected mock. Parallel tasks are not permission to integrate unverified
seams. Follow wyrd-spec then wyrd-plan after final design agreement; this request
asks for feasibility, not launching implementation or delegation. No agents or
production implementation were started for this readiness assessment.


The maintainer requested concrete remaining decisions with conventional-standard
recommendations. [Decision recommendations](decision-recommendations.md) is the
current consolidated choice list: saved-resource ownership/revisions; meter-v1
and recovery/retention; automatic analytics pricing versus pinned budget prices;
platform authority/defaults; Query profile persistence/privacy; and RUM consent/
session/retention/source-map tooling. It cites primary vendor/standards sources
and distinguishes conventional patterns from Wyrd-specific policy choices.
The maintainer subsequently agreed these decisions as recorded below; spec
approval remains separate. The RUM source-map detail adds debug
ID support as recommended by current primary documentation, retaining explicit
release/path matching; earlier release-only descriptions are incomplete.


Maintainer agreement/correction, 2026-11-25: decisions 1–5 in
[decision-recommendations.md](decision-recommendations.md) are agreed: saved
analytics ownership/sharing/revisions; exact metering/recovery; Gateway pricing
activation; platform authority/defaults; executed Query Profile/history. This is
design agreement, not spec approval. For decision 6 the maintainer rejects Wyrd
prescribing consent or retention for customer teams. Wyrd supplies collection
controls, SDK/build tooling, tenant-secure ingestion/storage/query mechanisms
and enforcement of configured retention. Customers own consent decisions and
integration, sampling/session policy, enabled capture and event/source-map
retention. Earlier RUM policy defaults are withdrawn; the revised responsibility
matrix supersedes them. This correction does not reopen the agreed browser SDK,
relay, Scribe/Bifrost, explorers, trace correlation or source-map capabilities.


RUM direction clarified and agreed, 2026-11-25: follow conventional Datadog-style
observability tooling. Ship documented operational SDK defaults and configurable
collection/consent controls. Normal initialization starts configured collection;
apps may opt into an initial stopped state or wire their own consent workflow.
No Wyrd consent/compliance policy engine, mandatory consent integration or
RUM-specific policy gate. Teams determine policy and retention; existing tenant/
deployment configuration governs server enforcement. Hard isolation, credential
and resource safety remain platform invariants. API naming/default tuning is
implementation-owned; do not reopen this as a customer-policy decision. See
[decision 6](decision-recommendations.md#6-rum-responsibility-boundary--agreed-direction).


## Agreed planning corrections — 2026-11-25

The maintainer agreed to preserve eight end-to-end tasks and spec revision 2.
RUM full review requires real saved analytics and Usage outputs (TASK-003 and
TASK-004), without delaying independent SDK/ingestion/source-map development.
Query-history proof explicitly separates creator/history authority from current
source permissions. Acceptance groups are divided into smaller test-first cycles
inside the same tasks. The [orchestrator plan](../implementation-plan.md) and
task scenarios record these scheduling/proof corrections; no product design or
specification revision is introduced.

## Observe SQL revision for terabyte scale — 2026-11-27 (exploring)

The proposal for Overview, Traces, Logs, Metrics and the stat strip at
terabyte scale is in [observe-sql-revision.md](observe-sql-revision.md). It
records page populations, read budgets and six implementation steps within
closeout task 2. Revised after review: recommend retaining child-span trace
membership (T1); specify start-time-aware sampled counter increases (M1);
withdraw the incorrect histogram and row-limit shortcuts; preserve existing
metric behavior pending explicit approval. It also records complete-group
selection, selection invalidation and SSR/client independent loading. Approximate
aggregates, lazy facets and every changed page/query remain proposals. Metrics
needs concrete query approval before implementation. No production code changed
for this revision. The maintainer subsequently approved T1 discovery: a Service
filter finds traces containing that Service anywhere, including child spans.
This does not approve new trace-summary calculations or concrete SQL.

For M1, the maintainer agreed reset-aware counter differences, then requested
OpenObserve-style rate semantics and the concrete SQL/reference proof as the
last design step before implementation. [Counter rate handoff](observe-counter-rate.md)
now records source/binds, rolling-window sizing and lookback, exact selection
and chart statements, retained modes/legend output, bounded groups and read
budgets. The [native comparison](observe-counter-rate-results.json) passes 63
case/evaluation checks: 61 match the extracted pinned OpenObserve function;
two preserve recorded-start resets and exact integer increases. It also proves
top-20 complete groups at two fixture sizes using two statements. Existing
support_desk.asks data exercised both source statements; final EXPLAIN exposes
sorting/window/range-join costs, not a claim of terabyte latency. No production
code or production tests changed for this proof. The handoff is ready for final
counter approval and implementation; other metric query shapes are separate.
