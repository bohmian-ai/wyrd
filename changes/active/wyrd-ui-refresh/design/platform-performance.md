# Platform Performance and private server diagnostics

Current handoff, 2026-11-25: the maintainer-agreed
[decision record](decision-recommendations.md) and
[merged-main reconciliation](notes.md#merged-main-reconciliation--2026-11-25)
govern this research. PR #244 is integrated. Earlier awaiting-agreement or
pending-integration language below is historical, not an open decision or scope
exclusion. The finalized design is ready for spec; no spec approval or production
implementation is implied.


Status: complete recommendation for maintainer agreement; not a finalized
design or approved specification. Scope: platform Performance and private
wyrd-server traces. Usage, Gateway analytics and Query Profile retain their
separate designs. Inspected OSS HEAD `b80c67cb6`, 2026-11-25. No runtime or
deployment configuration inspection, production edits or performance tests.

Maintainer agreement, 2026-11-25: reuse the existing ServerSampler,
OperatorExport/TenantExport traffic separation and single process ScribeOutbox.
Extend the existing operator branch with a privacy-filtered local Bifrost
destination and platform-authorized reads. There is no separate platform
outbox or new sampling/traffic-separation pipeline. This records agreement on
that correction and approach, not blanket approval of every proposed limit
or of a production specification.

## Problem and desired outcome

A platform administrator must identify fleet pressure, slow/failing Wyrd
operations and the server phase responsible, then inspect a server timeline
inside Wyrd. They must not receive customer prompts, results, SQL, resource
identities or access to tenant Observe data. The maintainer requires native
server trace browsing when Wyrd self-collects and agrees to Prometheus-backed
fleet metrics. Neither feature should introduce a new execution acknowledgement
or dependency on a telemetry backend for customer requests.

## What exists, what is reused, and what changes

| Capability | Verified today | Recommendation |
|---|---|---|
| Server instrumentation | Verification, Gateway, Bifrost and storage timings/counters and server spans already exist. | Reuse. Complete a panel-to-series/callsite inventory; add only missing observations required by a named panel. |
| Prometheus exposition | `MetricsBackend` installs the recorder; `metrics_router` serves `/metrics`. | Reuse. Do not build another recorder or time-series database. |
| Historical metrics query | No platform Prometheus read client/API/configuration found in inspected owners. | Build a bounded named-panel query adapter and platform HTTP/client contract. Prometheus supplies storage/history. |
| Operator tracing | One tracer provider, operator-owned sampling, configurable external gRPC exporter, bounded nonblocking export. | Reuse sampler, tracing lifecycle and external export; extend provider composition with a self-collection destination. |
| Tenant server-span copies | `TenantExport` and `ServerSpanSink` already project selected server spans through Scribe into the requesting tenant. | Reuse the projection/sink pattern and transport; keep this existing tenant path separate. Its field policy and destination are insufficient for platform privacy. |
| OTLP collector | Tenant-authenticated trace/log/metric receivers already feed Bifrost. | Reuse canonical trace projection/storage. No second collector daemon or loopback tenant credential is needed for local server spans. |
| Scribe delivery/storage | Outbox batching, peer delivery, group commit, memtables, staging, Oracle and Forge already exist. | Reuse. Add a narrowly authorized platform-span write variant through these owners. |
| Platform data owner | `SYSTEM_OWNER` exists for platform security audit. Provisioning/binding currently admit only audit there. | Extend that reserved owner to the existing canonical `bifrost.traces.spans` table. Do not provision a fake customer tenant or duplicate the span schema. |
| Platform auth/audit | PlatformCaller, platform sessions/credentials, authorization and audit staging already exist. | Reuse and add one read permission for safe platform telemetry. No tenant impersonation. |
| Trace reads/view | Tenant-scoped timeline/query logic and TraceWaterfall already exist. | Reuse query/projection/rendering mechanics; build fixed-owner platform list/detail endpoints and a platform host page. Do not reuse tenant credentials/routes. |
| Privacy enforcement | Current tenant copy uses a broader field policy; ordinary operator export is not this strict private diagnostic projection. | Build one closed, typed server-diagnostic projection before the platform outbox boundary. UI masking is not sufficient. |
| Performance UI | Approved mock; no production Performance routes found in the inspected platform host. PR 244 supplies the newer admin baseline. | Integrate that baseline, then implement the approved panels and native server-trace journey. |

Source owners: [metrics](../../../../crates/wyrd/wyrd-server/src/app/metrics.rs),
[telemetry initialization](../../../../crates/shared/wyrd-telemetry/src/lib.rs),
[sampling/projection](../../../../crates/shared/wyrd-telemetry/src/export.rs),
[Scribe outbox and ServerSpanSink](../../../../crates/wyrd/wyrd-server/src/scribe_outbox.rs),
[OTLP authentication](../../../../crates/wyrd/wyrd-server/src/grpc/otlp.rs),
[built-in provisioning](../../../../crates/wyrd/wyrd-server/src/components/platform/builtins.rs),
[reserved-owner binding](../../../../crates/vala/vala-bifrost-redux/src/catalog/tenant_table.rs),
[platform authentication](../../../../crates/wyrd/wyrd-server/src/components/auth/platform_extractor.rs),
[platform grants](../../../../crates/wyrd/wyrd-server/src/boot/init.rs), and
[trace rendering](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/TraceWaterfall.svelte).

## Connected implementation

There is one process ScribeOutbox, not a separate "platform outbox". Wyrd
already separates operator export from tenant copies in its tracer provider:
OperatorExport admits only operator-sampled spans and clears tracestate;
TenantExport uses the bound TenantSpanRoute and tenant_copy field projection.
Reuse that existing separation. The new local diagnostic destination attaches
to the operator branch; it does not create a third traffic-classification or
sampling system. A strict private projection is needed before exposing that
branch through the platform console because OperatorExport currently does not
remove arbitrary attributes/events/error descriptions; tenant_copy is applied
only to the tenant branch. "Platform" here describes ownership and authorized
read access, not an existing separately buffered export path.

```text
METRICS
existing Wyrd counters/histograms/resource ledgers -> /metrics
  -> deployment Prometheus-compatible backend
  -> platform-authenticated named-panel API
  -> Performance Overview / Memory / Verification / Bifrost / Gateway

SERVER TRACES
existing local wyrd-server instrumentation -> existing operator sampling
  -> trusted callsite + closed diagnostic projection
  -> existing bounded Scribe outbox and peer transport
  -> existing canonical traces.spans, owned by SYSTEM_OWNER
  -> fixed-owner platform trace list/detail API
  -> Performance / Server traces -> server waterfall and phase detail

TENANT EVIDENCE, unchanged destination and authorization
existing tenant behavior copies -> tenant traces.spans -> tenant Observe
```

## Collection and destination decisions

- Add deployment setting `telemetry.self_collect_server_traces`, default false,
  with environment override `WYRD_SELF_COLLECT_SERVER_TRACES`. Enabling it
  needs no customer API key or external OTLP endpoint. Configuration is operated
  through the existing deployment config/restart flow, not a new dashboard
  configuration writer.
- Retain `WYRD_OTLP_ENDPOINT` independently. Neither, either or both operator
  destinations can be configured. Existing tenant copies continue regardless.
  The strict platform projection applies to self-collected platform records;
  this feature does not redefine all existing external-export/log policies.
- Reuse the existing operator sample ratio: default 0.01, valid range [0,1].
  Ratio 0 means no operator samples, 1 means all eligible recorded server spans.
  Preserve the current rule that caller trace flags cannot force operator
  sampling. Do not add tail sampling or an always-record-failures promise.
- Reuse `WYRD_TRACE_FILTER`, default info. Debug verbosity can expose approved
  internal phase spans, but never bypasses the platform field allowlist. The
  page displays configured verbosity/ratio and sampling/loss limitations.
- Attach the self-collection sink after boot constructs Bifrost/outbox. Before
  attachment, skip/count diagnostic delivery rather than waiting or retaining
  an unbounded startup queue. Shutdown reuses the existing outbox drain order.
- Use one trusted internal writer identity restricted to SYSTEM_OWNER's
  canonical span table. Extend existing private peer delivery for this write
  when the emitting replica owns no Scribe. Public HTTP/OTLP requests cannot
  select this owner or writer, even with customer-supplied service attributes.
- Retain platform spans for seven days, fixed for this initial delivery.
  Apply the policy to this platform-owned table binding only, reusing the
  catalog/Forge retention owners; tenant trace retention does not change.
  Platform reads enforce the seven-day visibility window even if asynchronous
  physical cleanup lags. Platform telemetry is not customer billable ingress.

## Privacy contract: one authoritative projection

The boundary is before staging diagnostic writes on the existing process
ScribeOutbox. Construct a typed
safe diagnostic record; do not copy an arbitrary SpanData attribute map and
then delete known bad fields. Unknown fields and unknown operations are omitted.
Persist `projection_version=1` so future additions are explicit contract changes.

Select eligible spans using trusted local tracing callsite metadata and a
server-owned catalog of operations. Do not trust incoming OTLP `service.name`,
an attribute prefix, a client request header or an SDK span name. Use static
catalog operation names; ignore dynamic `otel.name` overrides. This extends the
existing catalog/projection owner rather than introducing another instrumentation
framework.

| Keep | Exclude |
|---|---|
| Opaque trace/span/parent identifiers and links between included server spans | Customer span bodies, client baggage/tracestate and links for navigating into tenant evidence |
| Server timestamps, durations, success/failure/cancellation and typed stable Wyrd error codes | Raw error messages, exception text, stacks and generic events/log messages |
| Static server operation, subsystem, phase, server role, version and server-generated replica ID | Tenant/user/account identifiers, user-supplied deployment/model/Card/table names, routes with raw path values |
| Numeric queue waits, byte/row counts, retries, resource pressure and closed outcome categories declared by that operation | Prompts/completions, tools/arguments/results, SQL/statements/binds/expression literals, URLs/queries, object paths and payloads |
| Registered numeric HTTP status and closed protocol/operation enums | Headers, tokens, cookies, credentials, free-form metadata and unapproved nested values |

Use process boot metadata for server identity, not forwarded attributes. Store
an empty status description; store no general span events or arbitrary resource
attributes. Drop rather than truncate a forbidden field. Cap a safe diagnostic
record at 4 KiB; an oversized record is dropped/counted. Revalidate the closed
schema at private peer ingress and use a dedicated safe response DTO at reads.
The second validation must not become an alternative policy owner.

Preserve opaque identifiers to correlate server work across replicas. Those
IDs authorize no tenant query. A server graph can have an omitted client parent
or filtered child; render an incomplete server view rather than fetching tenant
spans to fill the gap. No tenant selector, user-name filter, arbitrary SQL,
full-text error search or "open tenant trace" action exists on this surface.
Traffic timings/counts remain visible because that is the platform diagnostic
purpose; the contract protects customer identity/content, not the existence
of fleet activity. It is not an anonymity claim.

## Permissions and platform APIs

Add resource/action `platform_telemetry:read`, represented by
`Permission::platform_telemetry_read()`. It grants only the safe fleet metric
and server diagnostic contracts, never tenant Bifrost read access. Add it to
the existing built-in platform-administrator grant and reconcile existing
platform administrators through the existing provisioning owner. Other
platform users need an explicit grant; checking only a principal kind is
insufficient. Tenant credentials fail the platform extractor before querying.

Reuse PlatformCaller and PlatformAuthorization. Stage allow/deny audit through
the existing nonblocking audit path. Finish any authorization transaction before
calling the metrics backend or Oracle; do not hold an operator transaction
across network waits. Audit route and bounded operation metadata, never raw
query/backend secrets. Permission/session revocation is checked on every read,
including cached results; no browser cache bypasses authorization.

Proposed HTTP contracts, under the existing platform route owner:

| Operation | Input and result |
|---|---|
| `GET /platform/telemetry/status` | Backend/self-collection configuration state, sampler/filter, retention, last successful deliveries/samples and process-local queue/drop/failure health. No secrets or backend addresses. |
| `POST /platform/telemetry/metrics/query` | Registered panel ID, UTC range, role/replica and requested resolution; typed series, units, actual range/step, freshness and coverage. No PromQL or URL input. |
| `POST /platform/telemetry/traces/search` | UTC range, registered operation/subsystem, role/replica, outcome, minimum duration, cursor and limit; safe server-trace summaries. |
| `GET /platform/telemetry/traces/{trace_id}` | Safe server spans only, bounded pagination and coverage; unknown/not-retained IDs share one not-found behavior. No owner/tenant parameter. |

Define request/response types and stable errors in wyrd-spec, expose OpenAPI,
and extend the existing Platform client facade for UI and machine consumption.
The server read owner fixes SYSTEM_OWNER and traces.spans, uses fixed
parameterized queries and never forwards caller-selected SQL or tenant IDs.
It must not fabricate a tenant token to call the tenant route. Reuse Oracle
execution and canonical span decoding beneath that explicit platform authority.

Private names/helper placement are implementation-owned. These wire paths,
permission, owner, privacy and response semantics are specification decisions.

## Metrics panels and source semantics

Use the approved Overview, Memory, Verification, Bifrost and Gateway views.
Overview is a summary of their actual series, not another measurement pipeline.

| Area | Measures and source |
|---|---|
| Fleet | Replica scrape availability, role, request rate, terminal failures and latency from the existing runtime/HTTP/role registries and trusted scrape labels. |
| Memory | Managed/inflight/memtable/staging/scratch usage versus configured capacity from resource owners. Process RSS/CPU comes from configured deployment process metrics, separately labeled. |
| Verification | Active/queued work and oldest age, queue wait, terminal outcome, execution/phase/overhead timings and runtime capability health from existing verification registry. |
| Bifrost | Ingest attempt rate/ACK latency, memtable pressure, staging/publication backlog, terminal query latency/outcomes, scan/spill/queue and maintenance debt from Scribe/Oracle/Forge registries. |
| Gateway | Logical requests versus attempts/refusals, terminal latency, provider duration, Wyrd overhead and phase waits from current Gateway/HTTP owners; add a narrowly missing refusal population if the existing registry lacks it. |
| Collection health | Self-collection queue/known drops/failed deliveries, recent ACK and trace visibility; metric-backend availability/freshness. These are telemetry health, not durable business evidence. |

Fixed named-panel queries and metric meanings live with their existing telemetry
owners. Use rates over resettable counters and histogram quantiles with correct
aggregation. Gate stream-opening success is not successful query completion.
Summed replica memory is fleet consumption; capacity/ratios must use matching
replicas. Phase/worker compute sums are not elapsed wall-time partitions.

No in-server host inspection/sampler is added here. Deployments can supply
standard process CPU/RSS series through their existing collector; integration
documentation declares the expected metric names, units and trusted replica
mapping. When absent, show "process metrics not collected" while resource-ledger
panels continue to work. Configured capacity, allocator bytes, peak RSS and
current resident memory never substitute for one another. This preserves the
repository's portable server boundary and avoids unapproved platform-specific
inspection. All approved pages ship; source configuration is not a feature gate.

Scrape existing endpoints every 15 seconds in the documented deployment setup.
Use an operator-configured Prometheus-compatible URL and deployment-secret auth
material. Neither is accepted from requests or returned to browsers. Construct
one reusable client at boot, validate config then and honor normal TLS trust;
do not rebuild clients per panel. Support backend instant/range queries only.
Prometheus owns its retention; document a 30-day target and report unavailable
history honestly if the configured backend retains less. Bifrost is not a
second metrics history store.

Return only the closed panel dimensions: role, server-generated replica,
operation, phase, outcome and other owner-declared bounded enums. Discard
unexpected backend labels/annotations and raw backend errors. Prometheus must
not become a route around the trace privacy policy. Replica values come from
trusted deployment membership/scrape configuration, not customer metrics.

## Bounds and overload behavior

These are concrete proposed initial limits, not measured optimal settings.

| Boundary | Decision |
|---|---|
| Metrics request | Default last hour; maximum 30 days; no more than 64 series, 1,440 points per series or 8 MiB decoded response per panel. Server raises step to fit; never silently fabricates missing points. |
| Metrics load | Five-second backend deadline; four concurrent backend calls per server; ten-second bounded result cache, shared for identical safe queries after per-request authorization. Cancel superseded/disconnected requests. |
| Metric freshness | Recent-view samples older than 60 seconds are stale under the documented 15-second scrape. Historical views use their requested period, not that recent-view test. No-data, unconfigured, stale and unavailable are distinct from zero. |
| Trace search | Default last 15 minutes; maximum seven days; default 100 summaries, maximum 200/page. Stable cursor order uses start time and trace ID. |
| Trace detail | At most 2,000 spans/page and 8 MiB decoded response; stable cursor by start time/span ID. Mark missing/filtered/paged spans; do not infer complete distributed ancestry. |
| Trace reads | Five-second query deadline; two concurrent diagnostic queries per server, under existing Bifrost admission; overload returns retryable unavailable, not an unbounded queue. |
| Span admission | Reuse ServerSpanSink's try-acquire model with an independent 2,048-span producer cap for platform diagnostics and 4 KiB safe-record ceiling: at most 8 MiB payload before container/accounting overhead. Account complete ownership against existing outbox/global memory budgets as well. |
| Span batching | Reuse ScribeOutbox's existing linger, frame splitting, batching, delivery concurrency and group commit. No new per-span commit or second queue. |
| Sink failure/full buffer | Try-stage or drop/count; never await capacity, reserve payload slots, retry in the request, or fail a customer operation. Existing background retry is bounded by the outbox policy. |
| UI refresh | Refresh visible metric views every 15 seconds; trace search refresh is explicit. Pause hidden views and cancel older range/filter requests. Show partial results and source status per panel. |

Trace recording is best-effort and eventually visible after Scribe ACK, without
waiting for Parquet publication. Sampling, process death and overload can leave
missing traces. Report known drops separately from failed/ambiguous deliveries;
a failed batch is not an exact count of lost spans. Process-local health resets
at restart and cannot prove zero historical loss. Do not promise every failure
has a retained trace. None of this affects tenant evidence guarantees.

## Feedback prevention and latency

Mark only trusted internal diagnostic delivery/query work with a private origin
context and exclude it and its descendants from platform span projection.
Carry that origin through background dispatch and private peer work. Public
headers/OTLP attributes cannot request suppression. This prevents the server
trace write/read pipeline from recursively tracing itself. It does not disable
normal metrics, error reporting or required authorization audit decisions.

Customer request execution adds only bounded span projection/try-stage at the
existing tracing lifecycle boundary when sampled. No SQL, file IO, Scribe ACK,
capacity wait or remote exporter call is added to a request's synchronous path.
Unknown/disabled spans take a constant-time eligibility path; resources/clients
are constructed once. Canonical Arrow/OTLP encoding and transport remain in
the existing background writer. Bound retained data before copying it.

This is not the usage proposal's zero-added-accounting-work claim: trace
projection still costs CPU and small bounded allocations. Shared background
CPU/memory/IO can also affect a saturated deployment. Verify the actual cost;
do not describe async telemetry as zero overhead or silently weaken privacy
to reduce it. Drop diagnostics before allowing them to block customer work.

When Bifrost is unhealthy, metric panels can still explain pressure if auth and
the metrics backend are available; trace panels report unavailable independently.
When the metrics backend is down, retained trace browsing still works if Bifrost
is healthy. Self-observation cannot be an always-available external monitor for
a deployment that has stopped entirely.

## Observable proof and delivery

1. With only native self-collection enabled, ordinary SDK → server operations
   produce sampled server timelines visible to an authorized platform client
   and browser, without external OTLP or a customer credential. Existing tenant
   Observe still works with self-collection disabled and at operator ratio zero.
2. Submit recognizable tenant secrets through prompts, SQL, paths, names,
   baggage, headers, errors and nested attributes. Neither stored platform rows
   nor list/detail/metrics responses contain them. A fake wyrd-server OTLP
   resource cannot enter the platform stream. Debug verbosity preserves this.
3. Tenant credentials are refused by platform routes; a platform identity lacking
   the new permission is refused; an authorized platform identity cannot use
   the API to read customer traces, issue SQL or select another owner. Permission
   revocation applies despite response caching. No customer join/link bypass.
4. Representative single/multi-replica journeys expose the correct operation,
   phases, timing and opaque topology; omission, sampling, pagination and seven-
   day expiration render honestly. Duplicate delivery cannot duplicate graph
   nodes with the same trace/span identity. Viewing/writing diagnostics does not
   create an unbounded chain of new traces; audit remains active.
5. An unavailable/full diagnostic sink does not change successful customer
   outcomes or add synchronous waits. Oversize and forbidden fields are handled
   under the closed policy; backend deadline/response/series limits remain
   enforced. Counter reset, scrape outage and absent CPU/RSS render correctly.

Reuse existing journey infrastructure and existing tests where they already
prove behavior. New privacy/authorization assertions must inspect storage and
API boundaries, not just screenshots. Add no new fault-hook framework or
synthetic-load generator. No benchmark is requested or run by this design;
maintainer-requested measurements can compare existing workload lanes with
self-collection off/on for tail latency, throughput, resource pressure and
diagnostic loss. No measured latency result or invented regression budget is
claimed here.

Integrate PR 244's admin baseline before UI implementation. Implement the
authority/contract revision and reserved-owner provisioning, the safe internal
writer/projection, platform read APIs and metrics adapter, then connect the
approved UI with real journeys. This is sequencing of one complete delivery,
not permission to defer required pages. No architecture files, production
contracts, migrations or runtime configuration are changed by this proposal.

## Standards conflicts and handoff

Keep the two-plane security rule: platform credentials gain no tenant evidence
access. Keep async nonblocking recording, portable server behavior, existing
Scribe/Oracle ownership and closed metric labels.

One narrow authority revision is required: Bifrost currently defines
SYSTEM_OWNER as the "durable platform tenant for security events" and code
allows it only for audit. Extend it to privacy-projected canonical server spans
and add the platform-only capability above. This is an explicit new platform
data use, not an implicit permission inferred from existing audit ownership.
The spec must name this extension, writer/peer admission, new read permission,
configuration, API contracts, retention and privacy policy. Architecture owners
are [Bifrost platform sentinel/telemetry](../../../../architecture/bifrost-design.md#platform-audit-sentinel),
[server trace context/export](../../../../architecture/wyrd-design.md) and
[identity-plane separation](../../../../architecture/wyrd-security-posture.md#principal-and-credential-lifecycle).

All material choices for this recommendation are stated above. Remaining
private choices are helper/type layout, equivalent bounded query implementation
and component wiring within existing owners. Acceptance of this recommendation
is still the maintainer's decision; do not mark it finalized or start spec/plan
automatically. Other UI-refresh design questions remain in the main notes.

External corroboration: [OpenTelemetry sensitive-data guidance](https://opentelemetry.io/docs/security/handling-sensitive-data/)
describes data minimization and removal of attributes outside an allowed list.
[Prometheus HTTP API](https://prometheus.io/docs/prometheus/latest/querying/api/)
provides instant/range queries with resolution, deadlines and series limits;
Wyrd must still impose its own request/response/authorization/privacy bounds.
