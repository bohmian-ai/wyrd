# Wyrd UI refresh

Status: finalized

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
