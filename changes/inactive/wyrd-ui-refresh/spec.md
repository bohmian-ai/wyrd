---
id: SPEC-wyrd-ui-refresh
revision: 9
status: approved
---

# Complete the initial Wyrd UI

> CLOSE-001 reconciliation, 2026-11-30: the clauses below incorporate subsequent
> maintainer-approved closeout decisions. [Current design notes](design/notes.md)
> and their linked contract/page owners identify the implementation detail.
> Historical reviews, drafts and old task read tables do not reopen those decisions.
> This reconciliation makes no production or runtime-verification claim.

## Problem and outcome

Engineers can already inspect telemetry, Cards and verification, but Home is a
placeholder, Service/Model/Data lack their approved specialized pages, and Query
lacks the agreed workbench and executed operator profile. Observe has no Overview.
Tenant usage/Gateway administration and platform performance need connected
server capabilities as well as pages. Saved analytics and browser RUM need a
complete developer journey rather than frontend-only state.

After this change, an engineer can identify work on Home, inspect an exact
Service or component, investigate its telemetry, run SQL, inspect that run's
operator graph, and save/reuse a chart. A tenant administrator can investigate
accepted ingress and Gateway usage/cost/controls. A platform administrator can
inspect fleet performance and safe wyrd-server traces without tenant-data access.
Application teams can instrument browsers and investigate sessions and readable
errors using tenant-owned RUM.

For example, opening a Service's chart in Query preserves its selected Service
version and population. Running SQL returns results and a profile of that same
execution. Saving a chart and adding it to an Observe dashboard preserves its
revision; another viewer executes it with their own current data permissions.

## Agreement, baseline and scope

This specification records the [finalized design](design/notes.md) and
[agreed decisions 1–6](design/decision-recommendations.md). Supporting rationale:
[usage](design/usage.md), [Gateway and Query](design/gateway-performance-query.md),
[platform performance](design/platform-performance.md), and
[Observe, analytics and RUM](design/observe-rum-dashboards.md).
Their historical alternatives and superseded policy defaults are not additional
requirements. This spec is the single behavioral contract after human approval.

Baseline `24b19868e` includes main `57665045e3` and PR #244. Reuse its shared shell,
tenant Settings group, platform console, browser sessions, admin helpers and
working Secrets page. Preserve completed administration and Observe signal pages.

The approved [Svelte mock source](design/mock/src/) defines the implemented
page layouts and wording, including its corrected narrow layouts. Fixture
identities, counts, dates, prices, illustrative SQL column names and reference
placeholders do not define backend facts. Mock-static controls representing
agreed capabilities become functional. Missing mock coverage for Profile,
custom dashboards and RUM does not exclude their agreed behavior below or imply
approval of a particular unshown layout.

Core owns versioned generic usage measurement, pricing/rating, optional resource
and Gateway budgets/limits, policy activation/enforcement and retention. OSS
budgets default to tracking/reporting; rejection is explicit opt-in. Enterprise
supplies commercial plans, negotiated values, agreements and invoice/payment
integration using those same core contracts. No sample plan or price is hardcoded
in OSS; no separate enterprise enforcement engine is introduced.

Excluded: Session Replay/DOM recording, mobile RUM, direct public browser ingest,
a new general runtime/plugin system, a Gateway response cache, new SLOs or
throughput targets, and a platform optimization project. No initial UI described
here is deferred behind an old packet's feature gate.

## Approach and material constraints

Rust owns durable behavior and typed contracts in wyrd-spec. Existing clients
and the Svelte UI consume those contracts; no workflow persists only in browser
storage. Reuse Cards, Oracle, Scribe/group commit, the process ScribeOutbox,
object inventory, existing authorization/audit, chart components and WyrdView.
New mutable analytics/RUM configuration belongs in Postgres with tenant RLS;
telemetry and retained analytical documents belong in Bifrost.

The chosen flows are:

- Accepted memtable generations → background summaries retained with staging/
  publication → durable contribution/delivery state → grouped Scribe outbox
  deltas → tenant Usage and enterprise consumers.
- Existing Gateway execution/accounting → independent non-content call metadata
  and separately controlled payload capture → gateway.calls → tenant analytics.
- Existing operator sampling branch → allowlisted server record → existing outbox
  → private platform span binding → platform-only trace viewer. Historical fleet
  panels query the configured Prometheus-compatible backend server-side.
- One actual query execution → terminal metrics snapshot → bounded profile in
  the query protocol and asynchronous retained history → operator graph.
- Shared query/chart definitions and pinned dashboard references → common
  viewer-authorized execution → Service/Observe charts.
- Browser SDK → application's same-origin authenticated relay → validated RUM
  ingestion/Scribe → tenant Bifrost → sessions/errors/performance/trace correlation;
  CI source-map upload → private artifact lookup → readable error stacks.

Asynchronous delivery costs background CPU/IO/storage and delays visibility.
It is not zero-overhead execution or an unlimited durable buffer. Privacy,
current authorization, explicit missing-data states and existing resource
admission remain mandatory. Numerical bounds below are agreed initial operating
limits, not measured capacity claims. No new benchmark gate is required.

## Required behavior

### Pages and investigation

**REQ-001 — Navigation and visual completion.** A signed-in viewer can reach the
new pages through the existing tenant or platform shell. Tenant Usage/Gateway
extend `settings/(admin)` without changing public Settings URLs; Performance
extends `/platform/ui`. Pages follow approved mock composition, brand tokens,
light/dark modes and keyboard operation. At narrow widths Home places action
work before summaries, Query gives SQL/results full width with a closed,
keyboard-operable schema/examples disclosure, and Service badges/charts/editor
remain readable. Dense tables/code/diagrams scroll within labelled regions;
content does not bleed or widen the whole page. New controls use existing
safe-problem, loading, empty, denied and unavailable presentation as applicable.

**REQ-002 — Home.** Follow the agreed [Home contract](design/closeout-001-sql/home/overview.md):
latest ten matching failed executions from the shared Verify source, twelve
observed Service names ranked by errors then traffic with batched trends,
readable Card counts/five recent registrations and two removable starter charts.
Use the shared resolved range, SQL-owned values and exact investigation links;
do not infer unresolved work, health or failed requirements from a failed row.
Remove the superseded mixed-span summary, grouped action-needed panels and
Service pass-rate cells. Core sections render independently; missing/denied
observations remain distinct from zero.

Chart customization is personal per tenant/principal through existing Analytics
definitions and the agreed `wyrd.analytics_home_selections` pointer table under
tenant RLS. Existing Analytics owns GET/PUT/DELETE `/v1/analytics/home` and its
first-class SDK projections, without automatic MCP expansion. Defaults cause no
write; a saved layout replaces defaults and saved-empty remains empty. Reset
clears the pointer without deleting the dashboard. Preserve base-revision
conflicts and explicit create-success/select-failure recovery. Selected-asset
denial/failure never silently restores defaults or clears the selection. The
page owner fixes default seven-API/five-Bifrost ceilings, conditional skips,
custom-query bounds, dependency waves and native proof.

**REQ-003 — Service.** Follow the agreed [Service contract](design/closeout-001-sql/cards/service.md).
Overview presents the exact declaration, component graph/list, declared
verification bindings, deployment/correlation configuration, relationships,
metadata and YAML. Remove fixed Signals, the By-component runtime table,
attention/pass-rate judgments and observed correlation-status badges. Opening
Overview performs one shared exact Card operation and one inbound related page,
with no eager telemetry/result/Verifier-label reads. Its Verify link preserves
the Service name and resolved range across versions. Version choices load one
page on demand; exact references remain exact.

Charts retains four removable starters (operation volume, errors, duration
p50/p95/p99 and verification outcomes) and existing saved customization. Aggregate
recorded Service names across versions through the existing Analytics owner and
approved `family: true` composition. Persist removals, including saved-empty,
through existing dashboard revisions rather than another preferences store.
The four defaults cost four logical Bifrost statements; other distinct visible
declared/saved queries retain existing panel/concurrency/deduplication bounds.
Reuse accepted-result selection and SQL-owned range predicates; never restore
the removed Overview reads to populate another badge.

**REQ-004 — Model and Data.** Follow the agreed [Model](design/closeout-001-sql/cards/model.md)
and [Data](design/closeout-001-sql/cards/data.md) contracts. Retain exact
declarations/signature/schema/artifacts, metadata, paged relationships and
version/YAML navigation. Each Overview uses one shared exact Card, its existing
file manifest and one inbound related page; no automatic telemetry/results read.
Remove Model's generic telemetry tiles and duplicate drift plots, linking to
Observe/Verify under its exact subject identity and existing resolved ranges.
Remove Data's inline drift plots and all-Verifier crawl; the journey is Data
declaration → referencing Verifier in ordinary Relationships → Verify/results.
A baseline Data Card is not automatically the judged subject: do not add a
Data-subject filter claiming to find all its baseline uses. Preserve current
file/relationship permissions and selected-only content reads; no new Charts
tab, dataset execution/preview or replacement drift reader.

**REQ-005 — Observe Overview.** Overview is the tenant investigation entry
point; the obsolete GenAI tab is removed. One resolved absolute range and
URL-persisted Service/environment selection drive root-span request/error/
latency tiles and trends, an entry-span Service preview and recent failed roots.
Root reads use `parent_span_id IS NULL` and the root's own selected stamped
fields, without child-trace membership or UI deduplication. Service rows count
that Service's entry spans (`kind IN (2, 5) OR parent_span_id IS NULL`), grouped
by name/version/environment; they need not sum to root totals. The twelve-row
preview uses error-rate then stable identity ordering. “Traced services” counts
distinct Service names over the full selected entry population, independently
of preview rows and selector caps. Whole-range percentiles use their own pooled
population, never averaged bucket percentiles. Retain the approved approximate
percentiles, range-start trend bins, six-failure preview and independent selectors.

The [Overview page contract](design/closeout-001-sql/observe/overview.md) owns the
ten plain reads and their exact predicates/outputs. Remove obsolete coverage/
freshness, partial/population prose, Card-description hydration and logs-only/
metrics-only Service rows. Drill-downs preserve context in existing signal pages.
Sections render independently; a denied/failed source cannot hide working
sections, and missing observations are distinct from zero. Save as dashboard
creates an editable copy through shared analytics without changing built-in
Overview. This population rule applies to Overview; Traces retains child-span
matching under REQ-032.

**REQ-006 — Query workbench.** A viewer can browse/filter authorized tables and columns,
edit SQL and typed binds, select range/row limit, run/cancel, inspect typed Results,
configure Chart, inspect terminal Details and export under existing query bounds.
The editor uses the page surface in both modes and supports resizing by pointer
and keyboard. Results reuse the shared authored-SQL table treatment; Chart uses the
shared chart definition. Open in Query appears only in a host that can perform it
and preserves SQL, typed bindings, range and structured population context.

### Shared saved analytics

**REQ-007 — Durable definitions and revisions.** SavedQuery, SavedChart and Dashboard
are ordinary tenant resources, not new Card kinds. List/get/save/copy/archive and
revision/reference operations are server capabilities exposed to UI and machine
clients. SavedQuery stores SQL, typed parameter declarations, safe defaults and
context bindings; SavedChart stores visualization/column/unit configuration and
an inline shared query definition or exact SavedQuery revision; Dashboard stores
common bindings and placed read-only panels/exact chart references. Definitions
contain no results or credentials. Structural save validation does not execute SQL;
execution validates the actual schema and reports drift without deleting the asset.

**REQ-008 — Concurrent edits and references.** Saving with the current base revision
creates an immutable revision; a stale base returns conflict and preserves the
editor's draft. References pin exact revisions. Updating an asset does not change
existing placements until explicit Update to revision; Save as copy creates an
independent resource. Archive blocks new placements and preserves already referenced
revisions while needed, subject to current access checks.

**REQ-009 — Ownership and authorization.** The tenant owns asset lifetime; creator is
provenance. Custom definitions start creator-private and are shared explicitly to
users/roles through the tenant permission model. Read, edit and manage-access are
distinct; definition access never grants source-data access. Every execution uses
the viewer's current data authority. Sharing a placement does not publish private
dependencies: resolve their sharing explicitly or create an authorized copy.
User deactivation/deletion neither deletes nor publishes assets. Authorized tenant
asset management can recover maintenance/access without gaining telemetry rights.
Changes are audited without SQL or parameter values. Initial sharing is tenant-local.

**REQ-010 — Service chart sources and scope.** Service charts use the same definitions
and renderer for read-only built-ins, observed metric discovery, workspace assets
and optional `ServiceSpec.charts`. Declared charts belong to the exact Card version;
editing them follows the declaration/new-version workflow. Interactive saving creates
a workspace asset/placement associated with the Service family, using Service
definition authority without widening version-only grants. Creating or updating a
family-associated placement requires Service-family editing authority (or a broader
existing authorized scope); exact-version-only authority is insufficient and returns
a permission refusal. Reading a placement in an exact-version view checks that
version’s definition authority plus any referenced-resource access; it does not
grant another version or the underlying telemetry. Explicitly exact-scoped
execution binds the selected Service UID and directly declared exact component
UIDs; the common Oracle planning owner restricts applicable scans before
joins/aggregation to matching `workload_card_uid` or component `subject_card_uid`,
intersected with viewer authority. Service Charts also supports the approved
aggregate mode through existing `family: true` and selected Service name without
an exact UID: the same population-planning owner enforces `service_name` on every
data scan, including edited/saved charts, across versions. A parameter binding
alone does not enforce this boundary. Preserve ordinary table/asset/Card grants
and explicit exact-scoped execution elsewhere. Returned population metadata and
Open in Query represent the actual family or exact scope honestly. Unsupported
source scoping refuses the attachment; copying a declaration chart preserves
provenance without mutating the Card. Update the existing execution/population
authority for the approved additional family-name mode, not another executor.

**REQ-011 — Dashboard execution.** Observe Dashboards supports create/library/edit,
add existing chart, arrange/resize, duplicate, save/reopen and explicit sharing.
Reuse WyrdView's 12-column layout and maximum 24 panels, with a read-only panel
allowlist and no embedded scripts, HTML, arbitrary writes or credential-bearing
executor. Common range/bucket/Service/environment and declared scalar variables use
typed bindings, never SQL interpolation. Variable choices respect viewer data scopes;
saved filter selections do not edit the shared definition. Resolve pinned references
and range once per request; run at most four panel reads concurrently, deduplicate
identical reads within that request, cancel obsolete reads and isolate panel failures.
No result cache crosses authorization contexts. Hidden panels do not spawn independent
refresh loops.
Range/bucket resolution and typed bindings stay in the shared executor, while
source-specific time and supporting-identity predicates belong in SQL/shared
query owners. Remove blanket per-scan display-range injection; custom SQL must
use its declared range bindings. Keep viewer authorization, the selected exact
or Service-family population restrictions, admission, resource limits, deadlines
and cancellation.
This approved SQL-owned-time amendment adds no planner proof mechanism or
promise that arbitrary authored SQL prunes every table.


### Tenant ingress accounting

**REQ-012 — Metered intake and units.** Meter every newly accepted tenant evidence/custom
row and logical object intake once, including newly generated retained evidence.
Reads, retries/replay, physical copies, publication and compaction add no ingress;
deleting data does not subtract intake. Independent identical-content submissions
are new intake. Exclude accounting tables/control bookkeeping before calculation to
prevent recursion. Private platform diagnostics are not tenant billable ingress.

Meter-v1 counts non-null logical typed values: fixed declared widths (Boolean one
byte), UTF-8/binary content lengths, recursive visible container values/keys,
expanded dictionary/run-length values, and compact canonical Variant JSON with
sorted object keys and preserved array order. Null, managed bookkeeping and
transport/storage framing contribute zero. Decimal/temporal values use declared
logical widths. Do not substitute allocator/Parquet size or silently approximate
unsupported types. Meter version and source category are immutable per summary;
new unsupported logical types need an explicit meter contract before exposure.
Standalone Card/Artifact/File content does not contribute Bifrost ingress. That
category is measured as retained storage over time; Bifrost ingress includes its
own storage. Exclude internal accounting bookkeeping from recursive ingress
metering. Display integer bytes and explicitly labelled binary GiB for these
resource terms. Nothing has shipped: correct the current meter definition in
place, retaining its version field without a version bump, backfill or legacy
branch.

**REQ-013 — Shared background collection and real-time budget metering.** Calculate durable
hourly ingress usage from frozen accepted memtable generations on the existing bounded
persistence CPU lane. The source hour is UTC `wyrd_ingested_at`, not client event/publication
time. Preserve cross-hour/source sums in the existing versioned `StagedHotSourceRecordV1`
before WAL retirement; do not introduce a second local disk journal. Ordinary rewrites and
compaction do not emit new ingress. Separately, for real-time `bifrost_ingress` budget
enforcement, each Scribe pod increments an in-memory per-tenant `(day, month)` byte counter
from the batch byte size already computed at acceptance (no DB/network IO on the synchronous
append path) and syncs its absolute `server_id` totals every 5–10s to
`wyrd.tenant_ingress_budget_usage`, deleting expired periods and reading `SUM(bytes)` across
pods into its local budget cache.

**REQ-014 — Shared physical storage inventory and hourly reconciliation.** `bifrost.storage.objects`
records confirmed standalone physical additions/deletions (`<tenant_uuid>/{cards,evidence,rum}/...`)
for Card/File lookups and physical audit; stop recording `BifrostData`/`BifrostMetadata` files in
`bifrost.storage.objects` and never scan `bifrost.storage.objects` for usage reports or budgets.
An hourly background storage metering and reconciliation pass is the sole writer of
`wyrd.tenant_storage_summary` (`standalone_bytes`, `bifrost_bytes`, `stored_bytes`,
`measured_at`, `reconciled_through`) and `bifrost.system.storage_hourly` (`hour_start`, `origin`,
`end_of_hour_bytes`, `byte_microseconds`, `object_count`, `reconciled`; daily-partitioned,
13-month default retention): it reconciles each tenant's standalone prefix directly against
object storage (healing any crash-lost create or delete within ≤ 1 hour) and sums Bifrost
physical bytes (`tenants/<tenant_uuid>/...`) from Iceberg snapshot metadata / `vala.file_list`
for operational visibility only. Bifrost-owned files appear in `storage.stored_bytes` and
`storage_hourly` for operational visibility but never count toward standalone storage charges or
`object_storage` capacity budgets.

**REQ-015 — Direct Scribe usage emission.** After hot publication, Scribe submits the staged
record's `UsageSummary` directly to `bifrost.system.usage_hourly` under its deterministic batch
identity `(tenant, node_id, writer_epoch, wal_lsn_min, wal_lsn_max)` using Scribe's existing
group-commit ACK and batch-id dedup fence before retiring `StagedHotSourceRecordV1`; crash
recovery replays unretired staged records under the identical batch identity. Remove
`vala.usage_contributions`, `vala.usage_deliveries`, `vala.usage_projection_state`, and
`UsageProjector` (retaining only `accounting_start`). `bifrost.system.usage_hourly` uses Forge's
existing lossless bin-packing compaction with no custom aggregating compactor. Each active Scribe
node publishes its `oldest_unemitted_usage_at` watermark on its `vala.cluster_nodes` heartbeat.

**REQ-016 — Usage history, watermarks, pricing, and bounded budgets.** `bifrost.system.usage_hourly`
and `bifrost.system.storage_hourly` hold daily-partitioned hourly history with a 13-calendar-month
default and minimum retention (longer configurable via REQ-031). `GET /v1/usage` (HTTP + MCP)
reads bounded Postgres metadata (`accounting_start`, ingress/storage watermarks,
`wyrd.tenant_storage_summary`, SYSTEM principal and pricing revision) and executes at most two
strictly range-bounded Oracle queries over `[max(from, retained_from), to)` on
`bifrost.system.usage_hourly` and `bifrost.system.storage_hourly` — O(requested range), never
O(lifetime history). A range `[from, to)` is final (`provisional: false`) only when `to <= now`,
the ingress watermark `>= to`, and the storage reconciliation watermark `>= to`. For a calendar
month with pricing, any priced category whose usage is incomplete (predates `accounting_start`,
clipped by `retained_from`, or missing unreconciled storage hours) returns `null` for that
category and `null` for `total_amount` across both ingress and storage. Tenant/operator budgets
remain eventual (AllowAndReport by default, explicit Reject opt-in), backed by
`wyrd.tenant_ingress_budget_usage` and `wyrd.tenant_storage_summary` (zero Oracle scans in
`PolicyRefresh`), with per-resource staleness TTLs on `measured_at` (e.g., 5 minutes for
`bifrost_ingress` vs. 5–10s sync; 2 hours for `object_storage` vs. hourly reconciliation) after
which expired slots become `NotMeasured` and emit a staleness metric.

### Gateway administration

**REQ-017 — Metadata independent of payloads.** Reuse `bifrost.gateway.calls`; always attempt
bounded non-content metadata recording regardless of disabled, oversized or failed
payload capture. Reuse the runtime accounting result and existing outbox, with no new
synchronous persistence wait or payload-slot reservation for metadata alone. Recording
saturation/failure is visible as loss/health and does not change a successful call into
failure. Existing payload capture controls remain separate. This is analytical
recording, not crash-proof provider invoice accounting.

Call facts include logical outcomes and authenticated policy refusals, requested/
resolved model/deployment/provider, permitted attribution, normalized/provider-supported
usage detail, exact cost/currency/provenance, defined phase waits, first actual
content/token timing, generation duration and bounded structured retry/fallback attempts.
Unsupported cache/reasoning/audio/token/timing detail stays unknown. Attempts retain
outcome/duration/stable error category and available usage/cost without double-counting
logical calls, overlapping token dimensions or call-plus-attempt cost.

**REQ-018 — Gateway controls and Secrets.** Authorized tenant users can inspect/filter
Overview usage, failures, latency, usage/cost, unpriced populations and recording
freshness; manage deployment/credential bindings and existing access/model/capability,
fallback, capture, rate/token/concurrency and spending policy through their server
owners. Secrets links use existing provider credential identity and owner-specific
create/replace/revoke/renew workflows; secret values are never read back. Quota/budget
state remains distinct from eventually visible call analytics. For each applicable
quota/budget, show its configured limit, current consumption, remaining allowance,
reset time when applicable, and refusal reason. Read enforcement state from its
existing owner; label freshness and approximate cross-replica behavior. Missing
values remain unknown. Provider limits remain separate. Preserve current
approximate cross-replica quota behavior and unhealthy-state refusal; this change
creates no strict cluster-wide ceiling. Show cooldown state as replica-local.
Shared quota coordination keeps per-server request/token window and concurrency
aggregates in Postgres; budget spend is a per-server aggregate per budget subject and
period in a new `wyrd.gateway_usage_spend` table (migration owned by TASK-010), which
replaces the per-call `wyrd.gateway_accounting_entries` ledger. Postgres records no
calls; per-call cost stays in `bifrost.gateway.calls`. A cache miss never refuses a
valid call: it reads through once and fills.
Tenant dimensional exploration uses authorized Bifrost/control reads; fleet Prometheus
labels remain closed and do not expose tenant/principal/credential/model names.

**REQ-019 — Pricing.** Refresh genai-prices hourly in the server background. Validate and
automatically activate analytics snapshots, retain last-good data on failure and show
source/revision/age. Tenant custom prices override catalog rates. Preserve conditional/
historical effective rates, exact decimal currency and immutable per-call provenance;
unsupported conditions remain unpriced. Requests never fetch pricing websites.
Enforced monetary policies pin an explicit effective price revision; a policy change
updates it prospectively. Preserve both analytics and enforcement provenance where
different. An explicit Reject budget requires a supported bounded cost before dispatch;
AllowAndReport does not itself refuse unpriced routes. Preserve separately
configured UnknownCostPolicy. Missing cost is unknown, never zero. Neither estimates nor pinned budget
valuation are represented as the provider's final invoice.

### Platform performance and private server traces

**REQ-020 — Historical fleet metrics.** Performance's Overview/Memory/Verification/
Bifrost/Gateway panels use bounded server-side queries to an operator-configured
Prometheus-compatible backend. Reuse emitted metrics and trusted replica mapping;
no second metrics store, request-supplied backend URL/PromQL, browser credentials or
new host inspection sampler. Show managed resource usage separately from configured
capacity and real process RSS/CPU. Missing deployment process metrics is explicit.
Counter resets, matching fleet populations and histogram aggregation preserve metric
meaning. Query completion is not stream-open success; compute sums are not wall time.
Only closed safe dimensions leave the adapter; unexpected labels/raw backend errors
are removed. Backend outage leaves independently available trace panels usable.

**REQ-021 — Reuse operator collection.** Opt-in local self-collection extends existing
ServerSampler/OperatorExport, independent of external OTLP and TenantExport, using the
one process ScribeOutbox and canonical `traces.spans` binding under SYSTEM_OWNER.
Reuse ratio default 0.01, range [0,1], and trace filter default info. Incoming sampling
flags cannot force operator collection. Public requests/OTLP cannot select the private
writer/owner. Private peer delivery validates the same safe schema. Boot before sink
attachment skips/counts; shutdown follows existing drain. Tenant copies are unaffected
by disabling local collection or operator sampling. No always-retained-failure claim.

**REQ-022 — Privacy projection and recursion.** Before the existing outbox, construct
projection-version-1 records from trusted local callsites and registered static
operations, never by trusting service.name or copying arbitrary attributes and
subtracting known secrets. Include only opaque server trace/span topology, timing,
registered operation/subsystem/phase/role/version/replica, closed outcomes/error codes,
and operation-declared numeric counts/waits/pressure. Exclude tenant/user identifiers,
payloads, names/paths/URLs, SQL/binds/literals, raw exceptions/stacks/events, headers,
credentials, baggage/tracestate and tenant navigation links. Unknown operations/fields
are omitted; forbidden fields are dropped, not truncated. Trusted private diagnostic
write/read origin and descendants are excluded from platform projection to prevent
feedback while normal metrics and authorization audit remain active. A public header
cannot request that exclusion.

**REQ-023 — Platform authority and trace reads.** Add `platform_telemetry:read` through
existing platform authorization and built-in administrator provisioning. Authenticate
with PlatformCaller, recheck session/permission on every read including cache hits,
and stage nonblocking allow/deny audit. Release auth transactions before backend IO.
Platform reads fix the private owner/table; no tenant selector, arbitrary SQL, fabricated
tenant credential or implicit tenant Observe access. A safe trace viewer reuses canonical
rendering, shows filtered/missing ancestry honestly and cannot fill gaps with tenant
spans. Reads apply a seven-day visibility window even before physical cleanup
under REQ-031.
Duplicate delivery cannot duplicate trace/span nodes.

Typed platform HTTP/client contracts are `GET /platform/telemetry/status`,
`POST /platform/telemetry/metrics/query`, `POST /platform/telemetry/traces/search`,
and `GET /platform/telemetry/traces/{trace_id}`. Status exposes safe configuration/
health without backend addresses/secrets; metric input selects registered panels;
trace input selects bounded safe filters/cursors. Unknown and expired IDs share not-found
behavior. Operator-only access does not authorize tenant data joins.

**REQ-024 — Platform bounds and failure behavior.** Apply these initial limits:

| Boundary | Behavior |
|---|---|
| Metrics | Default 1h, maximum 30d requested; 64 series, 1,440 points/series, 8 MiB decoded per panel; raise step to fit and show actual range/coverage. Backend retention can be shorter. |
| Metric backend | 5s deadline, four concurrent calls/server, 10s bounded safe-query cache after authorization. Document 15s scrape; recent samples older than 60s are stale, distinct from no-data/unconfigured/unavailable. |
| Trace search | Default 15min, maximum 7d; 100 summaries by default, maximum 200/page; stable start-time/trace-ID cursor. |
| Trace detail/read | Maximum 2,000 spans/page and 8 MiB decoded; start-time/span-ID cursor; 5s deadline and two diagnostic reads/server under Bifrost admission. Overload is retryable unavailable. |
| Diagnostic producer | Independent 2,048-span cap, 4 KiB safe record ceiling, plus complete existing outbox/global-memory accounting. Oversize/full/unavailable recording drops/counts without request capacity/ACK waits. |
| UI | Visible metric refresh 15s; trace refresh explicit. Pause hidden views and cancel obsolete/disconnected reads. |

Reuse outbox linger/frame splitting/batching/concurrency/group commit; no second queue
or per-span commit. Bounded projection CPU/allocation may occur at sampled span completion,
but no synchronous SQL/file/remote-export/ACK or capacity wait enters customer execution.
Report known drops separately from failed/ambiguous deliveries and resettable local health.
Metrics and traces fail independently where their dependencies permit; self-observation
cannot monitor a deployment that has stopped entirely.

### Executed Query Profile

**REQ-025 — Same-execution profile.** UI runs request profiling explicitly; SDK/internal
runs opt in. Assign stable per-run node/stage identities and snapshot the actual
executed plan's metrics at terminal through the existing query protocol, preserving
distributed stages and distinct operators of the same type. A versioned typed
QueryExecutionProfile carries identity/status/class, phase timing, nodes/edges/stages,
metrics/units, actual versus estimated markers and coverage/truncation. Never parse
EXPLAIN text to reconstruct execution, rerun SQL to populate the profile, retain the
plan/Arrow buffers for history, or exceed the existing deadline for complete metrics.
Cancellation/timeout/worker loss yields available partial facts with honest coverage.

**REQ-026 — Profile investigation and history.** Profile presents a pan/zoom/fit operator
graph, measured row-flow edges, selected-node detail, expensive nodes and actual
scan/pruning/spill/memory statistics where available. Missing values are unknown.
Rank measured operator compute and label its share of summed reported compute;
separate elapsed wall time and overlapping/parallel compute. Initial insights derive
from measured evidence, never an unsupported performance judgment.
Asynchronously retain bounded compact documents through Scribe in
`bifrost.system.query_profiles`, default seven-day deployment-configurable retention;
read-time visibility remains here and physical expiry uses REQ-031.
Recording failure leaves query success intact and is shown. Reopening history by
request identity does not execute SQL. Creator or explicit history authority AND
current original source table/Card/payload permissions are required; revocation denies
access. Redact expressions/literals/binds/locators/secrets and retain no result rows.
Apply bounded query-protocol/result handling to immediate and retained documents.

### Browser RUM and developer tooling

**REQ-027 — Browser collection controls.** Provide a framework-independent browser-safe
TypeScript SDK entry without native addons, Node async-hooks or privileged client
imports. Configured initialization starts collection; applications may start stopped
or wire their own consent decisions through documented start/stop/clear controls.
Support navigation/SPA views, fetch/XHR resources, JS/unhandled errors, explicit named
actions, long tasks and LCP/INP/CLS with browser coverage/units and final/latest per-view
vital semantics. Unsupported APIs are unknown. Instrumentation and bounded asynchronous
batching/retries never await the endpoint in application rendering/network completion;
expose queue/drop/collection diagnostics. Stable event and batch identities survive retries, with batch-retry deduplication
enforced by Scribe's deterministic batch-id fence.

Implementing teams configure enabled signals, sampling, session/identity policy,
route/resource normalization, filters/redaction and allowed trace origins. Document
overridable operational defaults. No Wyrd consent UI/legal-policy engine, mandatory
consent integration or fixed customer retention rule. Do not automatically scrape
DOM text, form contents, request bodies, headers/cookies or fingerprint users;
supported sensitive identity/field capture requires deliberate configuration and
validation. Sampling is labelled; sampled observations are not total user traffic.

**REQ-028 — Authenticated RUM storage and analysis.** Use a tenant RUM application
configuration resource and managed `bifrost.rum.events`, not new Card kinds. The browser
sends to the application's same-origin relay; the relay holds the scoped existing
service credential and applies application session/abuse controls. Browser JSON/Origin
cannot choose tenant/authority. Server validation binds configured application and
allowed exact Service/release/environment context and stamps attribution/ingestion time.
Typed events retain session/view/event identity, kind/sequence, client time and measured
fields. Reuse Scribe admission/group commit and shared background usage accounting;
batch retries are deduplicated by Scribe's deterministic batch-id fence
(`Uuid::new_v5(application_id, batch_id)`) and duplicate `event_id`s within a
single batch are rejected by request validation, with zero per-event PostgreSQL
receipt writes (`wyrd.rum_event_receipts` removed); sampled-away events create
no stored ingress.

Provide application setup/collection diagnostics, viewer-authorized session timelines,
error and performance exploration and shared charts. Tenant event/artifact retention
is customer policy: event-table physical expiry uses REQ-031; source artifacts use
the existing object inventory/storage cleanup owner under configured policy.
No tenant event policy means retain; do not invent a hidden RUM default. Propagate
W3C context only to configured application API origins/paths. Allowed tenant trace correlation reuses existing server continuation
and viewer permissions; untraced requests remain valid resources. Platform diagnostics
never gain these customer browser records.

RUM exploration follows the agreed [Performance/Sessions/Errors contracts](design/closeout-001-sql/rum/README.md).
Rust owns aggregation and authorization; the TypeScript UI uses authenticated
HTTP/BFF reads. Remove unused public Rust/Python/TypeScript exploration-read SDK
exposures; no new MCP read tools. Preserve browser collection, relay, setup and
source-map producer capabilities. Performance has seven independent data reads;
sessions, error groups/occurrences and selected timelines use their fixed bounded
pages. Apply the page owners' ingestion-time range, filters, cursor reset,
independent-loading and overflow semantics; remove the superseded generic explorer
limit field without a compatibility alias. Native SQL/read/partition proof is
implementation work, not a new RUM product decision.

**REQ-029 — Source-map tooling.** Ship installation/configuration guidance and CI upload
client/CLI support for exact source-map identity: application/release/minified-path and
modern debug-ID injection/upload where used. Private object storage/inventory holds
artifacts; tenant metadata indexes them. Bounded background resolution validates the
match without arbitrary frame-URL fetching, preserves original stacks and mapping
status, and retries matching errors when a late artifact arrives. CI upload credentials
are scoped; event-read does not imply private source-code access. Explicitly
authorized artifact deletion may make resolution unavailable and must not be
overridden by hidden retained copies. Cards and standalone Files do not
automatically expire by age. Teams install the SDK/relay and deploy matching bundles/maps; they do
not implement collectors, queues, storage engines or stack resolvers.

### Delivery boundaries and authority

**REQ-030 — Connected delivery and authority updates.** Ship required server contracts
with their UI/machine consumers; old gating language and mock reference placeholders
do not defer them. Preserve existing SDK/HTTP/MCP/CLI ownership, typed schemas, stable
errors and current authorization on shipped surfaces. Update the owning architecture
for shared analytics, Service charts, usage/meter custody, Gateway metadata/prices,
query profiles and RUM. The agreed narrow SYSTEM_OWNER extension adds only safe
canonical server diagnostics and its internal peer writer/platform read capability;
it does not relax the two-plane boundary. Record that extension explicitly in Bifrost,
server telemetry and security authority. No production claims arise from mock checks.

**REQ-031 — Generic background expiration.** Wyrd provides collection and storage;
customers own retention policy. A tenant administrator can configure a durable
per-tenant, per-table expiration horizon through authorized, audited server
HTTP operations, the CLI and a tenant-admin Settings panel in the UI, with typed
wyrd-spec contracts and stable errors. The panel is a client of the same HTTP
operations and owns no workflow. No MCP tools or SDK projections are added. Tenant policy state uses Postgres RLS; a caller
cannot select another tenant or manage deployment-owned system policies.
Eligibility is declared per table with an expirable flag and optional bounds,
not coded per caller. No policy means retain for tenant tables; usage hourly
history has the explicit REQ-016 13-calendar-month default/minimum and permits
longer accounting retention. Deployment-owned tables use deployment configuration.

Forge owns generic background expiration, initially serving `bifrost.rum.events`,
`bifrost.system.usage_hourly`, `bifrost.system.storage_hourly`, private platform
traces and `bifrost.system.query_profiles`. It removes whole files for complete UTC time
partitions whose upper time bounds are older than the configured cutoff through
metadata-only Iceberg commits; expiry granularity is a partition, not a row.
Existing snapshot expiry and expired-object/orphan cleanup reclaim objects only
when reader windows, custody, unresolved attempts and other authoritative roots
permit it. Expiration adds no work or waits to ingest, Scribe admission/group
commit or query. REQ-023/026 retain their read-time visibility windows independently
of physical cleanup. Tenant separation and existing Forge lease/fence/recovery
rules apply throughout.

### CLOSE-001 shared resource policy foundation

The approved versioned TenantPolicyDocument/TenantResourcePolicyV1, independent
UsagePricingDocument and fixed TenantPolicySnapshotV1 contracts live in the
[policy owner](design/closeout-001-tenant-policy.md) and linked supplements.
Tenant-created optional budgets default to AllowAndReport; Reject is opt-in.
Protect operator terms separately from tenant edits, evaluate both sources and
derive has_budget from either source. Reuse the existing effective revision,
expected-revision concurrency, atomic activation and batched refresh/cache flow.
Do not introduce another public operator/tenant wrapper or coordinator.

Tenant creation inserts one policy/snapshot scheduling row. Startup runs the
background worker independently of requests. Disabled-budget tenants cache an
explicit Disabled entry. Hits perform no policy SQL; misses share one permitted
read-through lookup, never a measurement query. Unknown initial measurement
admits under approximate enforcement; failed configuration lookup is retryable
service-unavailable. The flow owner fixes the already-approved batch/timing/
lease ceilings, revision fences, notifications and period rollover.

Bifrost ingress has included storage. Standalone objects use current capacity
for quantity limits and exact byte-time for GiB-month estimates, without an
upload ingress charge. Resource pricing is pinned per UTC calendar month and
changes next month. Reuse existing decimal calculation/API precision; the UI
formats monetary values. Gateway spend remains separate. No commercial plan
names or example rates are hardcoded in OSS.

Tenant default retention and exact table overrides use existing Forge
eligibility/minimum/custody/reference protections. Cards and standalone Files
never auto-expire. Admin Card deletion owns attached files. Standalone completed
File deletion is DELETE /v1/storage/files/{upload_id}, using existing UploadId and
an explicitly assigned admin storage:delete grant, tenant scoped and refusing
Card-owned uploads. Cleanup supports safe retries; inventory deletion follows
confirmed physical deletion. Do not use provider age-expiration for completed
managed objects. Capacity recovery follows inventory visibility/refresh, never
refunds historical ingress or provider spend.

The [Usage page owner](design/closeout-001-sql/usage/overview.md) fixes the three
shared ingress/current-storage/storage-time reads, typed response and budgets.
Do not add Rust/Python SDK usage-read implementations; TypeScript receives the
UI-required projection. Update owning authority with the approved definitions.
Runtime/native proof of the integrated behavior remains implementation work.

Relevant governing authority: [product/server contracts](../../../architecture/wyrd-design.md),
[Bifrost custody](../../../architecture/bifrost-design.md#append-rotation-and-staging),
[platform sentinel](../../../architecture/bifrost-design.md#platform-audit-sentinel),
[security/permissions](../../../architecture/wyrd-security-posture.md),
[contributor and journey rules](../../../AGENTS.md), and
[UI design](../../../crates/wyrd/wyrd-server/wyrd-ui/brand/DESIGN.md).
Private helper/module/table names (except named public managed bindings), factoring,
SDK method spelling and equivalent algorithms remain implementation-owned.

## CLOSE-002: approved Observe and Verify reconciliation

Approved by the maintainer on 2026-12-01 and carried into planning by the
instruction to write CLOSE-002. The [finalized design](design/closeout-002/README.md)
and existing per-page SQL own the detailed composition. These are reconciliation
of implemented original tasks/remediations, not new implementations or an
extension of CLOSE-001. Its acceptance remains independent.

**REQ-032 — Existing Observe signal investigations.** Implement the approved
[Traces/Spans](design/closeout-001-sql/observe/traces.md),
[Logs](design/closeout-001-sql/observe/logs.md) and
[Metrics](design/closeout-001-sql/observe/metrics.md) query/interaction contracts
through existing shared loaders and authenticated hosts. Traces discovers a
trace through a matching child while root-duration and matching-span measures
retain their separate populations; one batch enriches only displayed trace IDs.
Lists use existing bounded cursor paging, and exact waterfall/record inspection
retains its approved identity scope and overflow behavior. Filters/validated
WHERE update all applicable panels and reset list cursors; facets/inspectors
load on demand and section failures remain local. Expose existing stamped
subject filters consistently through their current source/typed-filter owners.

Metrics uses DataFusion SQL for numeric and explicit-histogram calculations,
legend statistics and grouping, with approved cadence/ranking/precision semantics,
one active histogram view and paged Recorded points. No PromQL, browser statistics
or custom metric-server functions. SQL produces the plotted values; shared chart
shaping only groups/formats them, preserving each chart's SQL-owned ranking.
Open in Query exposes expanded producing SQL and typed binds. Exact statements,
selected-view/row/byte/HTTP/validation/wave ceilings and native-proof obligations
remain in those page files. Native-unverified compositions do not reopen approved
calculations. Existing internal links use SvelteKit hover preloading and reuse
a valid destination preload; list rendering never fetches every detail.

**REQ-033 — Verify discovery.** Reconcile existing execution discovery with
[the agreed overview](design/closeout-001-sql/verify/overview.md). Keep the one
shared execution-source calculation and accepted-checkpoint result selection,
including direct/no-result executions. Apply the same authorized range and typed
filters before cursor pagination and both chart/facet aggregates. Retain separate
Status/Verdict, range-start chart bins and the top-three-plus-Other Verifier chart.
The main Verify UI adds a Repository facet derived from recorded Repository
subject identity across policy versions; no provider/registry/PR lookup is needed
for that facet. Optional PR metadata comes only from the adapted flat source.

Lists fetch 51/display 50, paging only the list. Status/Verdict are open by default;
other facets load on open. Nine open facets cost twelve Bifrost statements; the
default two cost five, plus at most one bounded Card-label operation separately.
Sections render independently and stale loads cannot replace a newer selection.
Individual-requirement discovery, a Failed-ID field/facet, new Failed-cell reads
and their proposed writer/staging/schema machinery are excluded. Existing overall
failed-verdict filtering and detailed requirement inspection remain available.

**REQ-034 — Exact execution and PR inspection.** Reconcile the existing
[execution page](design/closeout-001-sql/verify/execution.md) and
[PR page](design/closeout-001-sql/verify/pr.md) against their approved queries and
existing server-owned actions. Session-source summaries page fifty frozen IDs
in recorded order using one shared ID-set read; drift context/history use the
accepted result and selected finish-time cutoff. Keep on-demand input, report,
output and finding-feedback reads, bounded lists/previews, exact links and
independent definition/content permissions. Do not add a member API, lifecycle
reducer or table, or read full status once per displayed member.

The PR UI consumes CLOSE-001's flat metadata with provider identity, cursor-paged
history/members, exact generation pins and frozen labels/header. Read the visible
members' execution summaries together, then recorded requirements separately so
output denial preserves readable status/verdict. A missing pin never substitutes
latest; admission refusal is separate from lifecycle/verdict. No inferred review
verdict, execution-input JSON membership, guessed admission window, label lookup
per member or verifier wait on PR recording. The page contracts fix the exact
queries, dependent waves, ceilings and missing/denied states. Reconcile removed
`generation`/`members` consumers across loaders, schemas, routes and components;
a predecessor UI-check waiver is not acceptance of these consumers.

CLOSE-002 also preserves the existing Dashboard editing/revision/sharing/execution
journeys under REQ-007–011 and their
[page contract](design/closeout-001-sql/observe/dashboards.md). Retain exported
StatStrip library behavior; no speculative rewrite is included. RUM, Cards/Home/
settings, Query/platform final reconciliation and whole-change proof stay in
CLOSE-003, with CLOSE-001 retaining its shared foundation obligations.

## CLOSE-003: approved remaining-page and collection reconciliation

The [finalized CLOSE-003 design](design/closeout-003/README.md) carries forward
the original-task/remediation reconciliation: Cards/Home, RUM, Settings Usage,
all four Gateway tabs, administration, supporting analytics collections and
Query/platform final integration. Experiment remains deferred; Observe/Verify/PR
page reconciliation remains CLOSE-002. Retain correct integrated behavior, apply
the agreed simplifications, remove obsolete machinery only when replaced, and
integrate the assigned compact-count/redacted issuer/Operator/platform salvage.
No frozen worktree merge, replacement query engine, new generic API or fourth
closeout task is introduced.

**REQ-035 — Bounded administration and analytics collections.** Follow the
agreed [administration](design/closeout-003/administration.md) and
[analytics](design/closeout-003/analytics.md) contracts and their linked
[administration SQL](design/closeout-001-sql/settings/administration.md) and
[analytics SQL](design/closeout-001-sql/analytics/collections.md) owners.

- Preserve People/Service-account filtering, current directory pagination,
  restriction/issuer labels and full filtered status counts; replace correlated
  enrichment with set reads for displayed IDs. Roles and all role pickers use
  50-row cursor pages, name-prefix search and exact-name selection independent
  of the loaded page. Role member counts stay distinct eligible direct/Group
  holders across all scopes. Compact Settings shell counts use two scalar
  reads through HTTP/UI-only `/v1/access/counts`; no exhaustive role array is
  carried through the layout. Preserve redacted issuer/Operator/platform lists
  and existing mutation/built-in/denial safeguards.
- Selected account access exposes a 50-grant page and continuation alongside
  the complete binding-derived permission summary and existing account fields.
  Preserve direct/provider/Group provenance and independent credential
  authorization. Three targeted data reads replace tenant-wide binding/group
  materialization; visible grants never determine the permission union.
- Existing analytics revisions/references expose 50-row cursor pages without
  adding UI screens. Revisions seek newest first; references seek stable asset
  ID plus pinned target revision, preserving current-referrer/archived membership.
  Exact viewer visibility precedes LIMIT using the existing access checker and
  all ceilings. Retain the global hidden-reference-entry count through a separate
  aggregate without exposing unreadable identities. Exact pins, saves, archive,
  copy and execution keep their existing meaning.

Update existing HTTP/shared-client/Rust/Python/TypeScript/CLI/MCP callers together
for the changed Role, account-access and analytics collection contracts. This
does not expand the HTTP/UI-only compact-count or redacted-list optimizations
to additional machine surfaces. Continuations are collection/parent/filter scoped,
reauthorized, and invalid mismatches use existing validation errors; filter
changes reset continuation. No cursor store, snapshot protocol, eager all-pages
loop or per-row request. Failures remain failures rather than fabricated zeros.
Fixed owner data ceilings are two for Roles, four for a directory page, three
for selected access, two for revisions and three for references; shared shell,
credentials and auth/control/transaction work are counted separately. These are
read ceilings independent of displayed rows, not claims of constant scan work.

Usage and Gateway implement their already-approved per-page SQL, typed projections,
loading and ceilings, consuming CLOSE-001's delivered policy/accounting sources
and removing stale `object_content` consumers. Query/profile and platform outcomes
retain REQ-006/020–026 and their existing owners. CLOSE-003 supplies final combined
journey, native plan, statement-budget and visual evidence across all three
closeouts through existing fixtures/runners, without rebuilding correct work or
claiming historical evidence proves the combined candidate. Predecessor output
and review status come from their existing task/state/review records; design
finalization does not declare CLOSE-002 passed or authorize implementation/Git.

## Acceptance observations

These observations define proof of the requirements above; they add no separate
contract. Use real client → WyrdTestServer/repository Postgres → client journeys at
the owning shipped surfaces, seam tests for real dependencies, and browser flows
for interactions. Mock fixtures alone cannot prove production integration.

| Obligations | Situation and expected observation |
|---|---|
| REQ-001–006 | Populate authorized Cards, results and telemetry; navigate Home → exact Service/component → Observe/Query. Values match source records, context survives navigation, and missing/denied sections remain honest. Compare approved mocks and production at matching light/dark desktop/narrow widths, including 320/390/768/1000/1440 responsive cases. No badge bleed, crushed work region, inert agreed action or obsolete GenAI tab. |
| REQ-007–011 | Save/reopen a query/chart, place it in Service and Observe, change a library revision and explicitly update one placement. Other placements stay pinned. Concurrent stale save conflicts without draft loss; archive/account deletion preserves authorized references. A shared viewer without data rights is refused per panel; permission revocation applies. Service scans and Open in Query retain the requested exact version/component population or the aggregate Service-name family population, including CTE/join paths; neither mode widens viewer grants or mislabels its executed scope. Private dependencies are not silently shared. Dashboard panel failure/cancellation preserves unrelated panels and bounded fan-out. |
| REQ-012–016 | Submit typed Bifrost rows and standalone objects through their owners, retry/reconcile and recover at custody/ACK/checkpoint boundaries. Logical Bifrost ingress is measured independently of standalone storage; inventory records confirmed physical lifecycle effects. No overlapping content charge or recursive accounting, regardless of encoding/slices, event timestamps, replay or compaction. Reconciled publication claims reuse one contribution identity, and each contribution belongs to at most one persisted delivery; retries/takeover preserve its delivery identity and contents. Usage output does not meter itself. Delivery count scales with grouped keys/flushes rather than request count. Stalling the projector leaves ordinary admitted append ACK/group-commit statements/syncs unchanged; source/wait audit finds no new foreground usage work. Sink outage/backlog, late hours, cutoff, tenant denial and provisional totals remain explicit. No performance benchmark or zero-contention claim is implied. |
| REQ-017–019 | Exercise success/failure/refusal, streaming, retry/fallback and supported provider dimensions with payload capture disabled/failed. Metadata remains independent, dimensions/costs are not added twice, and missing usage/pricing stays unknown. Price refresh failure preserves last-good; activation changes future analytics, pinned budgets change only on policy update, and old calls retain provenance. Explicit Reject budgets enforce bounded-cost admission; AllowAndReport does not itself refuse unpriced routes. Quota/budget displays match enforcement-owner limit, consumption, remaining allowance, applicable reset and refusal reason, with freshness/approximation labelled and missing values unknown; provider limits remain separate. Secrets actions use their existing owner. Metadata sink saturation does not stall or fail the call. |
| REQ-020–024 | With native self-collection alone, sampled real server work becomes visible to an authorized platform client/viewer. Inject recognizable secrets through tenant payloads, names, SQL, baggage and errors: neither platform storage nor responses contain them. Fake service names cannot enter the stream; tenant/platform authority cannot cross planes; revocation defeats cached reads. Full/failed sinks preserve customer outcomes and do not create recursive traces. Pagination/expiry/partial ancestry, counter resets, missing RSS/CPU, backend outage and request/response/concurrency limits render correctly; external export and tenant copies retain their independence. |
| REQ-025–026 | Run a query with repeated operator types and distributed work; results and profile come from one execution with distinct identities and stage metrics. Reopen history without executing. Cancel/lose a worker and observe partial coverage, not invented zeros. Wall/compute semantics and redaction survive serialization. Profile recording loss does not fail results; current source revocation denies history and retained documents do not hold results/plan buffers. |
| REQ-027–029 | Instrument a browser fixture through its authenticated relay, ingest view/resource/action/error/vital events, retry batches, and inspect authorized session/error/performance views. No privileged credential/native import reaches the browser. Configuration/start/stop/clear and unsupported API states behave as documented without mandatory consent wiring. Allowed origins correlate a backend trace; third-party requests receive no trace headers. Upload matching/mismatched/late maps with scoped CI credentials: only matching authorized artifacts resolve stacks, late arrival reprocesses, authorized deletion reports unavailable, and event-read alone cannot expose source code. Configured retention expires eligible Bifrost data; standalone Files and Cards remain until explicitly authorized deletion. |
| REQ-030 | Inspect shipped public contracts, SDK/machine consumers, migrations and owning authority together; every new durable/UI capability has its server owner and required journey proof. Confirm generic policy, budgets, measurement and pricing/rating remain OSS, while commercial plan terms, agreements, invoices and payments remain enterprise-owned. |
| REQ-031 | A tenant admin sets a horizon through real HTTP, CLI and admin UI panel surfaces; after a Forge pass, only older eligible partitions leave the live snapshot. Boundary/newer data and another tenant remain. Concurrent ingest and query keep their existing paths; unauthorized policy changes are refused and audited without mutation. No policy retains tenant data; usage defaults/bounds and deployment-owned policies are enforced. Snapshot expiry/cleanup respect reader/custody roots before reclaiming objects. |
| REQ-032–034 | Ingest actual telemetry and produce direct/queued/PR verification through existing owners, then use Observe, Verify and exact inspection in the authenticated UI. Plotted/query values agree; child discovery, cursor continuation and exact accepted-result/generation selection survive filters/navigation. Hold/refuse sections to prove local rendering and cancel obsolete loads. Capture fixed reads at two sizes and show relevant native time/identity pruning; unselected retries, missing records and denied sources never become invented judgments. |
| REQ-035 | Select/edit a Role beyond the first page; check filtered directories and compact shell counts, eligible direct/inherited duplicate membership, source redaction and denied reads. Page an account's grants while its complete permission union remains unchanged by the page; mutations refresh the first page and preserve other-source grants. Page revisions/references with mixed permissions, ceilings and multiple target revisions from one referrer; no readable entry is skipped by hidden candidates and the global hidden-entry count retains its meaning. Exercise existing shipped callers and fixed StatementCapture budgets at two sizes; native plans restrict the owning tenant/account/role/target population. No new history UI, permission resolver or all-pages loop appears. |

No new tests have been executed for this draft. The baseline's passing UI checks
and mock selfcheck are recorded in the design and are not acceptance evidence for
unimplemented capabilities. Plans will select focused existing runners and exact
new scenario commands under the repository workflow.

## Revision and approval

Revision 1: initial draft from the finalized design after integrating PR #244.
Revision 2: maintainer-agreed explicit Gateway quota/budget display contract and
unique publication-contribution identity/one-delivery membership, with matching
acceptance observations. These clarify the agreed design without adding foreground
accounting work.
No unresolved material design decision is carried into this draft. Approval is
for this behavioral scope and its stated limits, including the explicit narrow
platform authority extension; illustration and private mechanics remain non-normative.
Revision 2 approved by the maintainer on 2026-11-25 with the explicit agreement
and instruction to write the task packet and orchestrator implementation plan.
This approval authorizes planning; implementation execution and Git actions remain
caller-owned.
No tasks, production edits, staging or commits are part of this spec-writing step.

Revision 3: approved by the maintainer on 2026-11-25. The maintainer
amendment adds REQ-031 for generic background expiration and assigns physical
expiry to TASK-009; REQ-016/023/026/028 reference that owner. The maintainer also
confirmed the 13-calendar-month usage-history minimum and that policy surfaces are
HTTP, CLI and the admin UI panel only (no MCP or SDK projections).

Revision 4: approved by the maintainer on 2026-11-25. Change Requests no longer
exist in Wyrd. REQ-002 drops the Change Request action and the New Change Request
button, REQ-003 drops the Service page's Change Requests section, and the
verification table no longer expects Change Requests. The mock's Change Request
elements are out of scope.

Revision 5: approved by the maintainer on 2026-11-26. REQ-018 names the TASK-010
Gateway coordination storage: per-server spend aggregates in `wyrd.gateway_usage_spend`
replace the per-call `wyrd.gateway_accounting_entries` ledger, and a cache miss reads
through instead of refusing a valid call.

Revision 6: approved by the maintainer on 2026-11-26. Verifier result rows in
Bifrost carry `verifier_ref` beside `verifier_card_uid`, and pages listing Verifier
results read the Verifier name from the row instead of a registry lookup.


Revision 7: reconciles maintainer-approved CLOSE-002 design decisions from
2026-12-01, followed by the explicit agreement and instruction to write its task.
REQ-005 adopts the settled smaller Overview, stamped root/entry populations and
independent distinct-Service count. REQ-011 records approved SQL-owned time.
REQ-032–034 record existing Observe/Verify/PR reconciliation and the Repository
facet while excluding requirement-level discovery. CLOSE-001's revision-6
foundation scope and execution/review obligations are unchanged. This records
existing approvals; no implementation, predecessor PASS or runtime proof is claimed.

Revision 8: records maintainer-approved CLOSE-003 decisions and the explicit
instruction on 2026-12-01 to finish SQL/specification reconciliation for planning.
REQ-002–004 now reflect the later approved Home/Service/Model/Data page contracts;
REQ-010/011 and their acceptance observation distinguish the approved family-name
chart population from preserved explicit exact-version/component execution.
REQ-028 records the settled HTTP/UI-only RUM exploration scope and page bounds.
REQ-035 records the agreed administration and analytics collection completions,
including coordinated existing-caller updates and corrected read ceilings.
The linked SQL owners complete the previously supplied sketches, without new
product choices. CLOSE-001/002 retain their prior task contracts and acceptance
records; revision 8 adds no predecessor implementation or review obligation.
This records existing human approvals and authorizes planning, not implementation,
new review, staging, commits or runtime-proof claims.

Revision 9: approved by the maintainer on 2026-12-02 for CLOSE-003 remediation
(`CLOSE-003-R1`, `CLOSE-003-R2`). REQ-013–016 separate real-time budget metering
(in-memory per-server Scribe counters synced to `wyrd.tenant_ingress_budget_usage`,
reconciler-only `wyrd.tenant_storage_summary`, and per-resource staleness TTLs)
from durable OLAP usage history (direct Scribe emission from `StagedHotSourceRecordV1`
to `bifrost.system.usage_hourly` under existing lossless Forge bin-packing, removing
`vala.usage_contributions`, `vala.usage_deliveries`, `vala.usage_projection_state`,
and `UsageProjector`; hourly storage reconciliation into `bifrost.system.storage_hourly`
with `bifrost.storage.objects` scoped to standalone lookups/audit only; watermark-driven
finality and uniform `null` pricing on incomplete ingress or storage). REQ-028 removes
`wyrd.rum_event_receipts` per-event Postgres writes on RUM ingest in favor of Scribe's
existing deterministic batch-id fence (with intra-batch duplicate `event_id`s rejected
by `RumBatch` validation). Authorizes `CLOSE-003-R1` and `CLOSE-003-R2`; no
implementation, commits, or runtime proof yet.
