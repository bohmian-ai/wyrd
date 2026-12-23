# Remaining implementation decisions

Status: decisions 1–5 agreed by the maintainer, 2026-11-25. Decision 6 follows the maintainer direction below: conventional configurable
observability tooling, with policy owned by the implementing team.
This is not an approved spec or production implementation. This is the current decision
list; earlier discussion sections remain evidence rather than additional gates.
The agreed full initial UI scope remains unchanged. Use the existing corrected
Svelte mock as the visual source of truth.

## 1. Saved analytics ownership, sharing and updates

Recommend tenant-owned SavedQuery, SavedChart and Dashboard definitions stored
as mutable control-plane resources with immutable revisions in Postgres/RLS.
Creator is provenance; account deletion does not cascade into asset deletion.
Custom resources start creator-private; sharing uses existing tenant permissions
for definition read/edit/manage-access, not a new role system. Tenant asset
management can recover orphaned assets, without gaining underlying data rights.
Service workspace charts attach to the Service family and inherit its definition
authority; execution binds the selected exact version/component population.
ServiceSpec.charts remains inline declaration content versioned with its Card.

Use explicit pinned revisions for chart/query references, optimistic concurrency
for saves, Update to revision and Save as copy. A referenced revision remains
resolvable while referenced, but current access is always rechecked. Deletion
archives the resource and blocks new placements; existing reference access is
not an authorization bypass. Sharing a dashboard does not silently share private
query/chart dependencies; publish authorized dependencies explicitly or copy.
Every panel executes with viewer data scopes. Reuse WyrdView and existing chart
forms, common typed range/filter bindings, 24-panel bound and bounded execution.

Conventional basis: [Grafana dashboard permissions](https://grafana.com/docs/grafana/latest/administration/user-management/manage-dashboard-permissions/)
and [library panels](https://grafana.com/docs/grafana/latest/visualizations/dashboards/build-dashboards/manage-library-panels/)
support reusable assets and permissions. Grafana propagates library changes to
all placements; pinned updates are an explicit Wyrd recommendation for stable
versioned evidence, not a claim that every observability tool does this.

## 2. Exact metering and recovery contract

Keep the agreed background-only path. Freeze meter-v1 in usage.md: non-null
logical typed values, UTF-8/binary content lengths, recursive containers,
expanded encoded values and canonical Variant representation. Exclude internal
managed bookkeeping and framing. Opaque objects use completed accepted file
length without decompression. Decimal GB is 1,000,000,000 bytes. Meter version
is immutable per contribution; future encoding changes get a new version.

Freeze stable object acceptance identity, per-publication contribution identity
and persisted immutable aggregate delivery identity. Replay/reconciliation
reuses identity; independent intake counts again. Summaries follow existing
staging/publication custody before WAL/staged cleanup. Retry dedup receipts
remain protected while delivery is unresolved; hourly records are deltas, not
repeated cumulative snapshots. Keep every proposed recovery detail in usage.md
as required behavior, with private SQL/helper placement implementation-owned.

Recommend 60-second background delivery target after staging/publication,
13 calendar months of hourly accounting by default, explicit accounting start
and no fabricated historical backfill. Freshness is end-to-end and not a
60-second intake guarantee. Late usage belongs to original ingestion hour;
enterprise must reconcile before closing an invoice. SaaS tiers/pricing/caps
remain enterprise-owned; delayed accounting is not a strict admission counter.
No usage lock, calculation, per-request record or new ACK enters request flow.

Conventional basis: [Stripe usage reporting](https://docs.stripe.com/billing/subscriptions/usage-based/recording-usage-api)
explicitly permits batching, asynchronous processing, preaggregation and stable
identifiers for retries. [CloudWatch pricing](https://aws.amazon.com/cloudwatch/pricing/)
uses uncompressed OTLP payload size for relevant ingress, supporting separation
of ingress and compressed storage. Wyrd's logical-value encoding and 13-month
retention are product choices, not universal billing or legal standards.

## 3. Gateway price activation

Keep hourly background genai-prices refresh, custom overrides and historical
rate provenance. Automatically activate validated snapshots for analytics;
retain last-good data on fetch/validation failure and show its age. Resolve
historical effective-time rates; never rewrite an already recorded call cost.
Unsupported conditional pricing remains unpriced rather than flattened.

Recommend enforced budget policies pin a specific effective price revision.
Changing that revision is an explicit policy update, applying prospectively;
a call retains both analytics price provenance and enforcement policy/rate
revision when different. Do not present budget valuation as provider invoice
truth. If an enforced route cannot be valued, require a supported/custom price
or refuse that route; never treat unknown cost as zero. Routes without monetary
budgets can run and report unpriced usage. This is proposed behavior to reconcile
with existing governance owners, not an assertion already implemented.

Conventional basis: [genai-prices](https://github.com/pydantic/genai-prices)
supports historical and conditional pricing. Separate pinned enforcement from
auto-refreshed estimates is a Wyrd control-stability recommendation rather than
a standard supplied by that project.

## 4. Platform telemetry authority and defaults

Accept the narrow SYSTEM_OWNER authority extension and platform_telemetry:read
permission from platform-performance.md. Reuse existing operator sampling/export
branch and the single process ScribeOutbox. Construct allowlisted safe server
records, with no tenant payload/identifier/query/credential fields. Public
requests cannot select the internal writer. Platform reads use fixed private
scope and never tenant Observe or arbitrary user SQL.

Use configured Prometheus-compatible range queries for historical fleet panels,
with credentials only on server. Default last hour, 15-second visible-page
refresh, at most 30-day requested history subject to backend retention; stale,
unconfigured and missing remain distinct. Local trace self-collection is opt-in,
reuses the existing sample ratio/filter and retains seven days initially. Accept
the bounded API, queues, deadlines and drop/coverage reporting already specified
in platform-performance.md as proposed initial defaults, not measured optima.
Private diagnostics are not tenant billable ingress. This requires explicit
authority changes, not a new tracing pipeline.

Conventional basis: [Prometheus range-query API](https://prometheus.io/docs/prometheus/latest/querying/api/)
and [OpenTelemetry data minimization](https://opentelemetry.io/docs/security/handling-sensitive-data/).
Seven-day retention, allowlist fields and Wyrd permissions are our policy choices.

## 5. Executed Query Profile contract

Profile the actual UI query run; SDK/internal callers opt in. Stable per-run
node/stage identity, typed units, measured/estimated distinction, partial metrics
and redaction belong in a versioned wire document. Snapshot the executed plan
at terminal, without retaining Arrow buffers/plan or executing again. Deliver a
bounded profile through the query protocol; asynchronously retain its compact
history through Scribe. Profile-history recording loss does not change query
success and is shown explicitly. No query results or raw binds in that history.

Recommend seven-day profile retention by default, deployment-configurable.
Reading requires creator or explicit query-history authority AND current source
permissions; tenant/platform administrator labels alone are not a bypass.
Opening an old profile after source permission revocation is denied. Keep
redacted expressions/literals and bounded coverage/truncation. Wall time and
accumulated operator compute remain distinct. Initial insights derive only from
measured scan/pruning/spill facts. Graph, expensive nodes and details are agreed;
the persisted document/access/default-retention contract is the decision here.

Conventional basis: [Snowflake Query History/Profile](https://docs.snowflake.com/en/user-guide/ui-snowsight-activity)
provides the interaction reference. Wyrd's retention, protocol and privacy are
explicit choices, not copied Snowflake semantics.

## 6. RUM responsibility boundary — agreed direction

Maintainer correction: Wyrd provides developer tooling and server capabilities.
The implementing team owns consent and retention policy. Earlier prescriptions
of consent-off, 100% sampling, 15-minute/four-hour sessions and 30-day retention
are withdrawn as Wyrd product decisions. Vendor defaults are examples, not
requirements. Decisions 1–5 are agreed. The maintainer directs Wyrd to follow conventional
observability tooling: documented SDK defaults and optional configuration, with
consent and collection policy owned by implementing teams. No RUM-specific
consent/compliance gate, mandatory consent integration, or custom policy engine
is part of the design. Normal SDK initialization starts configured collection;
applications may configure an initial stopped/not-granted state and connect
their own consent flow when appropriate. SDK operational defaults are documented
and overridable; they are not assertions of permission to collect.

### Wyrd owns reusable mechanisms

- A browser-safe SDK that collects supported navigation/view, resource,
  error, named action and performance events; attaches stable session/view/
  event identity, application/release context and permitted trace correlation;
  and batches/retries within documented resource limits off application waits.
- Explicit configuration/control APIs for start, stop, clearing pending events,
  enabled event kinds, sampling, session policy, route/resource normalization,
  allowed trace origins and filtering/redaction. No consent UI, jurisdiction
  inference or legal-policy engine. The SDK honors the host application's
  configured state and settings; initialization behavior is explicit, never
  an undocumented consent assumption.
- Application/Service-scoped ingestion through the agreed relay, typed validation,
  tenant attribution, stable retry identity/deduplication, resource/abuse bounds,
  Scribe/Bifrost persistence and shared background ingress accounting.
- Tenant-configured retention using existing storage/catalog/maintenance owners,
  with authorized management and actual expiry/cleanup enforcement. RUM does not
  invent a fixed 30-day rule. Unconfigured RUM retention resolves through the
  existing tenant/deployment retention policy; if that owner requires explicit
  configuration, setup requires it rather than silently creating a new default.
- Session/error/performance queries, viewer-authorized explorers, shared charts,
  source-map upload/identity indexing and bounded stack resolution. No arbitrary
  URL fetches from browser frames. Preserve original stacks and mapping status;
  retry mapping when a matching uploaded artifact arrives.
- Private source-map storage and scoped CI upload credentials. Tenant configures
  retention for source artifacts as well as events. Early map deletion makes
  corresponding stack resolution unavailable; show this honestly rather than
  overriding the tenant's choice or retaining a hidden copy.
- Hard tenant boundaries, credential protection, payload/queue/concurrency limits
  and safe server parsing are Wyrd invariants. Tenant policies may be subject to
  the deployment's authorized limits; these are distinct from consent choices.

### Implementing team/tenant owns application policy and integration

- Which applications/users/environments to instrument and which signals to enable.
- Whether/when collection is permitted; consent UI, legal assessment and wiring
  their application decisions into SDK start/stop/clear APIs.
- Session sampling, session boundaries/identity persistence, explicit user identity
  if desired and authorized, and data filtering/redaction appropriate to the app.
- Event and source-map retention through tenant configuration, including the cost
  and diagnostic consequences of their choices.
- Installing/configuring the SDK, hosting/configuring the relay using their
  application's authentication/abuse controls, and configuring trace origins.
- Generating/uploading exact source maps in CI with release/debug identifiers,
  deploying matching bundles, and protecting CI credentials.

Wyrd supplies the SDK, controls, ingestion/storage/analysis and build tooling;
teams supply their application-specific policy and wiring. Teams do not need to
write collectors, queues, source-map resolvers or a RUM storage engine. Cross-
tenant isolation is never optional. Sensitive field capture must be deliberate,
not accidental scraping; supported field/identity contracts require explicit
configuration and server validation, not arbitrary payload pass-through.

Datadog [configuration controls](https://docs.datadoghq.com/real_user_monitoring/application_monitoring/browser/advanced_configuration/)
and [source-map tooling](https://docs.datadoghq.com/real_user_monitoring/guide/upload-javascript-source-maps/)
remain mechanism references, not authority for customer consent/retention rules.
Session Replay and mobile RUM remain separate scope decisions.

## Implementation-owned choices and verification

No further maintainer decision is needed for equivalent helper/type placement,
component factoring or private table/method names. Numerical queue/response
bounds must be explicit in spec where externally observable; they are initial
operating defaults, not universal standards or measured capacity claims.

PR #244 is integrated at `24b19868e`; see notes.md for the verified production
owners and merge checks. Record the agreed choices and owning authority changes
through the spec workflow, then plan isolated parallel tracks against frozen
contracts. Verify shared/chart permissions and conflicts; meter replay/crash/
retry/no-hot-path-wait behavior; price refresh/failure/history; platform privacy/
revocation/overload; same-run Query profiles and partial metrics; consent,
sampling, source-map matching/reprocessing and browser-to-server trace journey.
Use exact SDK/HTTP/MCP and browser journeys at the owning tiers. No additional
production work, benchmark or agent delegation is authorized by this document.

## Agreed specification clarifications — 2026-11-25

The maintainer agreed to make two existing design details explicit in spec revision 2:

- Gateway quota/budget presentation shows configured limit, current consumption,
  remaining allowance, reset time where applicable and refusal reason, from the
  existing enforcement owner. Label freshness and approximate cross-replica state;
  missing values stay unknown and provider limits remain separate.
- Each publication claim creates one tenant-qualified usage contribution with a
  unique publication identity. Reconciliation reuses that identity and validates
  identical contents. Each contribution belongs to at most one persisted delivery;
  retries/takeover preserve delivery identity and contents. This is background-only.

These clarifications do not approve the whole specification or start implementation.
