# Observe Overview, saved analytics and browser RUM

Current handoff, 2026-11-25: the maintainer-agreed
[decision record](decision-recommendations.md) and
[merged-main reconciliation](notes.md#merged-main-reconciliation--2026-11-25)
govern this research. PR #244 is integrated. Earlier awaiting-agreement or
pending-integration language below is historical, not an open decision or scope
exclusion. The finalized design is ready for spec; no spec approval or production
implementation is implied.


Status: research and recommendations for discussion, not an approved spec.
Inspected OSS HEAD `b80c67cb6`, 2026-11-25. The maintainer requested an Observe
Overview mock implemented by Claude Code with Opus 5.5, RUM/custom-dashboard
research and reusable chart/query saving for Service and Observe. No production
implementation is authorized by this design. Preserve all prior packets and
agreed Usage/Gateway/Performance/Query decisions.

## Desired user journeys

1. Open Observe Overview, choose a range/environment/Service, identify unusual
   observed behavior and open the matching traces, logs or metrics with context
   preserved. Unknown telemetry is not a healthy zero. No obsolete GenAI tab.
2. Run a useful query, save it, configure a chart, then use that chart on a
   Service page and an Observe dashboard without rebuilding it in another UI.
3. Create a dashboard, add existing charts, arrange panels, bind common filters,
   save and reopen/share it within the tenant. Each viewer reads data with their
   own permissions, not the author's credentials.
4. Instrument a customer browser application, observe page/interaction latency
   and errors, then follow an allowed browser request to the application's
   server trace. This is customer application RUM, not an assumption that Wyrd
   should automatically monitor its own UI or expose it to platform admins.

## Existing capabilities and gaps

| Area | Exists / reuse | Extend or build |
|---|---|---|
| Observe | Traces, Logs and Metrics views; URL range/filter/navigation state; signal loaders and drill-downs | Overview page/load composition and meaningful cross-signal populations. Overview tab is currently disabled; GenAI is an obsolete disabled tab to remove. No claim these signal pages are broken. |
| Charts | ChartInputSchema supports timeseries, bar, stat, table, SQL, range, column mappings and units; shared Chart renders them | Durable query/chart definitions and save/edit/reopen flows; server contract for the shared definitions. |
| Dashboards | WyrdView/ViewDocumentSchema already provide 12-column layout, max 24 panels, drag/resize and keyboard controls, shared range, isolated panel errors/cancellation | Definition storage, library, permissions, revision handling, variables, save controls, reference resolution and bounded server fan-out. Layout callback alone is not persistence. |
| Service charts | Approved mock shows built-in, recorded metric and Service-declared charts | Current ServiceSpec has no charts field; the mock's ServiceSpec.charts section is a proposed contract, not current behavior. Add its contract deliberately or revise the design explicitly. |
| Telemetry backend | Authenticated ingestion, Scribe/outbox/group commit, canonical signals, Bifrost SQL, Service correlation and trace continuation | Reuse for browser-related data; no new storage engine or platform collector. |
| Browser collection | TypeScript SDK has authenticated OTLP helpers and native client support | Existing otel.ts imports AsyncLocalStorageContextManager; package exports Node/native-backed APIs. It is not a browser RUM SDK. Browser-safe instrumentation, transport and consent/privacy lifecycle are new work. |
| Saved analytics / RUM state | No saved-query/chart/dashboard CRUD or RUM application/event owner found in inspected server/spec/migration owners | Server-owned durable resources and typed public contracts, not localStorage or a frontend-only workflow. |

Evidence: [Observe layout](../../../../crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/observe/+layout.svelte),
[Observe URL state](../../../../crates/wyrd/wyrd-server/wyrd-ui/src/lib/observe-host.ts),
[chart/view schemas](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/schemas.ts),
[WyrdView](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/WyrdView.svelte),
[ServiceSpec](../../../../crates/wyrd-spec/src/card/service.rs),
[Service mock](mock/src/pages/ServiceCharts.svelte),
[TypeScript telemetry](../../../../sdks/wyrd-sdk-ts/wyrd/src/otel.ts),
[SDK exports](../../../../sdks/wyrd-sdk-ts/wyrd/package.json).

## Observe Overview proposal

Keep Overview a bounded investigation entry point over the existing signal
tables. Shared range, environment and Service selectors feed every section.
Use observed root/server-span populations for request/error/latency summaries,
not all nested spans. Label the population and sampling coverage; count of
sampled traces is not total unsampled application traffic. Do not add trace
count to log count or compare unrelated denominator populations.

Recommended composition: concise volume/error/latency/active-service summary;
coordinated traffic and latency/error trends; service activity table as the
dominant work region; recent error trace/log examples; per-signal coverage and
last-observed information. No invented SLO verdict, platform hardware panels,
or second Verify dashboard. A missing signal has an explicit collection/empty
state; one unavailable section does not blank the others.

Reuse existing Observe predicates, executors and typed query results. A server
overview load resolves one absolute range and executes a small bounded set of
parameterized aggregates and recent-record queries as the requesting tenant
principal. Return separate section status, units and population labels. Respect
existing Card/payload/table scopes. Range and investigation context remain in
the URL. Drill-downs use the existing trace/log/metric routes and real filters.

Do not save transient panel output. Saving a useful chart calls the same saved
analytics owner described below. The built-in Overview remains a product view;
"Save as dashboard" creates an editable copy using the same document format,
rather than mutating everyone's Overview.

## Saved query/chart implementation recommendation

Use three ordinary tenant-scoped server resources, not new Card kinds:

| Resource | Definition |
|---|---|
| SavedQuery | Stable ID/revision, title/description, SQL, typed parameter declarations and safe defaults, required context bindings. No result rows or credentials. |
| SavedChart | Stable ID/revision, title, inline QueryDefinition or an exact SavedQuery revision reference, visualization type, x/y/series columns, unit and display options corresponding to current ChartInputSchema. |
| Dashboard | Stable ID/revision, title/description, common range/filter declarations and placed panel/chart references using the existing ViewDocument layout. |

Put the canonical query/chart/dashboard wire contracts in wyrd-spec and durable
definition/revision metadata in wyrd-sql/Postgres under tenant RLS. Bifrost
continues to store/query telemetry and audit, not mutable UI configuration.
The server analytics owner validates/saves/resolves/runs these resources;
UI, SDK, CLI/MCP clients consume the same capability. Reuse existing auth,
request IDs, stable errors, audit staging, typed parameter binding and Oracle.
Introduce no general arbitrary-script execution or plugin/component loader.

Use immutable saved revisions with optimistic concurrency: save supplies the
base revision; a stale editor gets a conflict and retains its draft. Panels
pin exact chart/query revisions. Changing a library chart never silently
changes every existing Service/dashboard. "Update to revision" is explicit;
"Save as copy" creates an independent resource. Saving from a query offers
Save query or Save chart. Save validates the definition structure without
executing SQL or persisting results. Preview/execution checks selected columns
against the actual authorized query schema; schema drift is an explicit chart
problem rather than destructive deletion of the saved definition.

Store/query reusable QueryDefinition once as a shared contract. Inline query
definitions are needed for portable Service declarations and quick chart
authoring; exact saved references are needed for shared library provenance.
Do not implement different SQL/parameter/chart semantics for the two forms.
Resolved rendering input can still be today's ChartInputSchema; extending
reference/parameter support belongs at its server/loader owner.

Default resources to private ownership; sharing grants read/edit through the
tenant permission model. Resource access and telemetry access are independent:
being able to open a shared dashboard does not grant its source tables or
captured payloads. Run every panel as the viewer, recheck current permissions,
and show unauthorized per panel. Do not execute as the author or use public
share links in the initial recommendation. Credentials and secret defaults
never enter definitions or share URLs. Audit changes by resource/revision,
without logging SQL or parameter values.

Deletion blocks new placements and preserves already referenced revisions
until their references are removed; hard deletion never silently breaks an
existing dashboard. Definition histories do not retain query output. Provide
list/get/save/copy/delete and references/revision selection through typed
analytics APIs, with tenant/object-scoped read/write authority. Exact table
names and method layout are implementation-owned; persisted revision and
authorization behavior must be named in the approved spec.

## Ownership recommendation

The maintainer agrees with the shared-resource direction and asks to settle
ownership. Recommendation: tenant is the durable owner; creator, association
and access are separate fields. No user-owned storage silo or user-deletion
cascade for saved analytics.

| Definition | Association and access |
|---|---|
| Chart declared in ServiceSpec | Part of that exact Service declaration; Card versioning and Service authorization govern edits/definition access. |
| Workspace chart saved to a Service | Tenant-owned with a Service-family association; definition access/editing follows that Service's existing authority. The creator remains provenance. It does not mutate the Service declaration. |
| Custom Observe chart/query | Tenant library resource with creator provenance; private to creator by default, explicitly shared to tenant users/roles when requested. |
| Custom dashboard | Tenant library resource with creator provenance and its own read/edit sharing. Referencing a chart does not transfer its ownership or grant additional access. |

Use the same resource contracts and API for each context. Saving to a Service
requires Service editing authority and makes its chart definition available
under the Service policy. Adding a private library definition to a shared
Service/dashboard must explicitly resolve its definition-sharing dependencies
or create a shared copy; never silently publish the author's private query.
Reading an associated chart still requires the viewer's own data permissions.
The workspace association follows the logical Service family so every release
does not need another chart copy. The selected exact Service version supplies
the execution population; declared ServiceSpec charts remain owned by their
exact declaration. Editing an attachment cannot widen a version-only Card
grant into family-wide authority.

User deactivation/deletion neither deletes nor publishes these resources.
Explicit tenant management authority can reassign maintenance/access without
gaining source telemetry permissions. User attribution is history, not the
resource's lifetime. Personal favorites/recent items can be per-user UI state;
they are not a separate ownership model for chart/query definitions.

This is the current ownership recommendation, awaiting agreement; the user's
question does not by itself approve private/shared defaults or inheritance.

## Service Charts: one definition, separate authoring modes

Preserve the approved mock's three useful sources:

- Built-in charts: product-owned read-only definitions using the shared chart
  contract. Copy to a saved chart to customize.
- Recorded metrics: discover observed metric series through existing metrics
  tables and correlation, then use the same renderer. Do not create a stored
  chart asset for every series automatically.
- Declared Service charts: add optional ServiceSpec.charts containing stable
  local chart names and the shared portable ChartDefinition. They are versioned
  with the Service; editing follows a new Card version/declaration flow.

Interactive "New chart" or "Save chart" creates a workspace SavedChart and
places it in a Dashboard associated with that Service family; it does not
rewrite an immutable Service Card. Add existing charts through the same library
picker used by Observe dashboards. A chart copied out of a declaration retains
its source Card/ref for provenance but becomes independently editable.

Service population recommendation: bind the exact Service UID and its directly
declared exact component UIDs from the selected Card version. At each source
scan, restrict to matching workload_card_uid, or a subject_card_uid in that
declared component set, before aggregation/joins. Use these real managed
dimensions, not the mock's illustrative service_card_uid spelling. Resolve
component references through existing Card authority and intersect this
population with the viewer's existing permissions; it grants no access.

Add this structured population context at the common analytics/Oracle planning
boundary, applying it through subqueries/CTEs rather than SQL substitution or
requiring an author-written WHERE clause. Oracle already applies a logical-plan
restriction for verification reads in restrict_verification_rows; reuse that
planning pattern while keeping the new Service population semantics explicit.
This is a required extension, not an existing generic Service-query feature.
Reject Service attachment when a source cannot honor its declared population.
Unrestricted cross-service charts belong on general dashboards instead. Open
in Query retains and displays the same structured population context so the
inspection does not silently broaden its results.

## Custom dashboards: reuse the view engine

Provide Observe → Dashboards with create, library, edit, duplicate, save,
reopen and tenant sharing. Use WyrdView for layout/rendering and existing
Chart/table/stat components, with the current 24-panel bound. Add a panel
picker and inspector, not a second chart renderer or layout engine.
Validate dashboard panels against a read-only component allowlist (the shared
Chart's timeseries/bar/stat/table forms and explicitly supported read-only
panels). A saved ViewDocument cannot embed arbitrary catalog write actions,
JavaScript, HTML or a credential-bearing executor.

Common variables initially cover time range, bucket, Service and environment;
custom variables have declared scalar types and bind positions. No SQL string
interpolation. Preserve current range convention ($1/$2 bounds and $3 bucket)
when adapting existing chart SQL; additional named roles resolve to explicit
positional bindings. Variable choices are read under the viewer's data scopes,
not a tenant-wide unrestricted facet query. Saved filter selections are views
of a dashboard, not mutations of the shared definition.

Server resolution reads exact pinned revisions once, resolves a shared range
once and executes panels through a bounded per-principal scheduler. Reuse
existing Bifrost admission, cancellation and result limits; initially run at
most four panel reads concurrently per dashboard request. Cancel obsolete
ranges, deduplicate identical reads within that request and never share result
caches across authorization contexts. Isolate panel errors. Refresh is explicit
or a bounded visible-page interval, not a new browser timer per hidden widget.

[Datadog dashboard configuration](https://docs.datadoghq.com/dashboards/configure/)
supports widget organization and access control; [template variables](https://docs.datadoghq.com/dashboards/template_variables/)
provide common filter values and saved selections. Those are the conventional
capabilities to reuse in Wyrd's vocabulary. This is not a claim of parity with
Datadog's entire widget/integration/public-sharing catalog.

## Agreed RUM direction: browser execution evidence

Current responsibility correction: the maintainer rejects prescribing customer
consent, sampling/session and retention policy. The [agreed decision 6](decision-recommendations.md#6-rum-responsibility-boundary--agreed-direction)
supersedes policy defaults proposed below. Wyrd owns mechanisms and tenant/server
invariants; the implementing team chooses policies and configures the controls.
Consent-off/100%-sampling/fixed-session/30-day recommendations are withdrawn,
not still-open requirements. Retention uses tenant configuration and existing
retention owners, including source artifacts. Follow conventional configurable SDK initialization and optional consent
controls; no mandatory consent integration or RUM-specific policy gate. Exact
SDK API shapes and operational defaults are implementation-owned within that
contract, not another customer-policy design exercise.


The maintainer agrees to the complete browser RUM journey, 2026-11-25:
browser-safe framework-independent SDK; application/Service/environment/release
setup; relay-first ingestion into existing Scribe/Bifrost; session, performance
and error analysis; backend trace correlation; and developer tooling including
source-map upload and readable error stacks. Framework adapters follow actual
needs. This is agreement on direction and capability scope, not approval of all
suggested numerical bounds, schemas or API shapes below. Session Replay is a
separate scope decision; event timelines do not depend on DOM recording. Mobile
RUM and direct public browser ingestion are not included in this agreement.

Browser RUM needs more than accepting OTLP spans. [Datadog's browser model](https://docs.datadoghq.com/real_user_monitoring/application_monitoring/browser/data_collected/)
includes sessions, views, resources, errors, long tasks and actions. Add browser
performance and application journeys first: navigation/SPA views, fetch/XHR
timing, JS/unhandled-promise errors, explicit named actions, long tasks and
Core Web Vitals. Correlate them to application/release/environment and exact
Service context. Keep RUM tenant-owned; the private platform diagnostics stream
does not acquire customer browser payloads.

Use LCP, INP and CLS with their actual units and supported-browser coverage;
missing APIs are unknown, not zero. [Google Web Vitals](https://web.dev/articles/vitals)
defines these measures, and the maintained [web-vitals library](https://github.com/GoogleChrome/web-vitals)
is preferable to hand-implementing INP/session-lifetime logic. Its addition
would be an explicitly justified browser dependency, not a mock dependency.
Aggregate final/latest samples per view and vital before percentile queries;
do not count intermediate updates as independent page experiences.

Use a browser-safe TypeScript SDK subpath with no native addon, Node async-hooks
or privileged WyrdClient imports. Browser OpenTelemetry instrumentation remains
[experimental/mostly unspecified](https://opentelemetry.io/docs/languages/js/);
reuse W3C trace context and applicable SDK pieces deliberately rather than
claiming today's Node exporter is a complete RUM solution.

Recommended first delivery path:

```text
Customer browser SDK (consent + sampling + bounded event batches)
  -> customer application's same-origin relay/BFF
  -> authenticated, application/Service-scoped Wyrd RUM ingestion
  -> existing Scribe admission/group commit
  -> tenant bifrost.rum.events
  -> RUM explorer/session timeline/vitals/error views
  -> same saved-query/chart/dashboard owner and renderer
```

The relay holds the existing service credential; the browser never receives a
tenant API key. Reuse the application's session/CSRF and abuse controls. Wyrd
derives tenant and allowed application/Service from authenticated configuration,
not browser JSON or Origin alone. The relay does not assert that an anonymous
browser identity is a Wyrd principal. Origin/CORS is not authentication.

Add one typed managed rum.events table and a small tenant control-plane RUM
application configuration resource, not new Card kinds or another ingestion
engine. Event records carry stable event/session/view identity, kind/sequence,
client time, typed measured fields and canonical ingestion time; server-stamped
attribution and Service scope remain authoritative. Application/release mapping
is validated against configured Service releases. Existing table-scoped reads
and sensitive-payload rules govern explorers and SQL.

Batch asynchronously (proposed starting bounds: five seconds, 100 events or
64 KiB, whichever comes first), with bounded retries/queue/drop reporting.
Retain the same batch/event identity on retries and resolve once-only event
identity across batches; a plain event_id column is not deduplication. Do not
stall application rendering/network requests or lose normal telemetry because
the collection endpoint failed. Count all accepted RUM data through the agreed
shared background usage path; sampled-away events are not billed as stored
ingress and sampled counts are not total user traffic.

Privacy defaults: collection off until the host grants consent; ephemeral
anonymous session identity; no DOM text, form values, bodies, headers, cookies,
geolocation, raw query strings or persistent user fingerprinting. View/resource
names use explicitly normalized route/resource templates, not arbitrary full
URLs. Named actions use explicit application instrumentation rather than DOM
text capture. Validate/redact again server-side. On consent withdrawal stop
observers and clear queued data. Session Replay is a distinct DOM-recording
feature and is not silently included under "RUM".

Inject W3C trace context only into configured application API origins/paths;
do not attach headers to every third-party request. Reuse existing server trace
continuation and tenant trace timeline for correlation. RUM view/session IDs
are correlation, not permission. Preserve untraced requests as valid RUM
resources. [Datadog's RUM/APM correlation](https://docs.datadoghq.com/real_user_monitoring/correlate_with_other_telemetry/apm/)
also makes traced URL selection explicit.

The meaningful alternative is direct browser ingestion with a deliberately
public, write-only application token, strict schema/origin controls and hard
abuse budgets. It simplifies installation but adds a new untrusted ingestion
authority and abuse/billing boundary. Recommend relay-first for Wyrd's current
credential model; do not call a public token secret or embed an existing tenant
credential. Choose this consciously if one-script direct install is required.

## Decisions to settle and observable proof

Recommendations, not yet maintainer-approved:

1. Shared SavedQuery/SavedChart/Dashboard resources and pinned revision/copy
   semantics; private-by-default tenant sharing and viewer-authorized execution.
2. Keep declared charts versioned in ServiceSpec while interactive saves create
   workspace assets; apply the structured Service/component population above
   through the shared Oracle planning owner.
3. Reuse WyrdView for custom Observe dashboards, with typed variables and a
   bounded common execution owner rather than parallel chart systems.
4. RUM direction and relay-first collection are agreed, including source-map
   developer tooling. Session Replay and mobile RUM remain separate scope
   decisions; full vendor parity is not claimed. Detailed contracts and bounds
   below remain implementation proposals until reconciled for specification.

Proof should follow the actual journeys: save/reopen a query/chart; reuse it in
Service and Observe; verify pinned edits/conflicts and permission revocation;
isolate a failing dashboard panel; preserve shared range and cancellation; and
collect browser view/vital/error/resource events into a tenant timeline linked
to an allowed server trace. Test no privileged browser credential/native import,
no forbidden automatic capture, retry deduplication, sampled populations and
unsupported browser states. Use existing journey/browser infrastructure; no
new benchmark or fault-hook framework is required by this design.

This is a larger observability capability addition, not just enabling existing
tabs. Record the product boundary in architecture: browser evidence linked to
Wyrd Services supports observed-system assurance; no new general agent runtime
or claim that Wyrd already matches all observability products. The earlier
"nothing gated" initial UI scope remains intact; this research does not remove
or defer any agreed page. No production implementation or schema migration was
performed during this research.


## Mock delivery and verification

Claude Code Opus 5.5 (`claude-opus-5-5`) implemented the Overview inside the
existing [packet Svelte mock](mock/README.md), wired through `src/App.svelte` at
`#/observe` and reusing its admin shell. Preview:
`http://127.0.0.1:4175/#/observe`. Build and the full mock selfcheck passed:
11 canvas pages × two modes; 164 admin/Observe checks (41 cases × two modes ×
two widths); existing journeys × four and Observe journey × four. Final
screenshots include desktop dark and mobile light inspection; tables scroll in
their labelled regions rather than overflowing the viewport. Existing Query
accessibility warnings remain. Fixture pooled latency is approximate, documented
in the mock README; real pooling remains a production requirement. This delivers
the Overview mock only: RUM direction is agreed; instrumentation, saved resources and custom dashboard
persistence remain unimplemented. Detailed saved-resource recommendations are
not approved by the RUM agreement.
