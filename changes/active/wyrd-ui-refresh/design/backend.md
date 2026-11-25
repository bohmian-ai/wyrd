# Backend implementation research

Current handoff, 2026-11-25: the maintainer-agreed
[decision record](decision-recommendations.md) and
[merged-main reconciliation](notes.md#merged-main-reconciliation--2026-11-25)
govern this research. PR #244 is integrated. Earlier awaiting-agreement or
pending-integration language below is historical, not an open decision or scope
exclusion. The finalized design is ready for spec; no spec approval or production
implementation is implied.


Status: recommendations for maintainer discussion; not an approved spec.
Inspected 2026-11-25 at OSS HEAD `b80c67cb6`. This is source research, not
runtime verification. Revalidate affected owners after incorporating PR 244.
SaaS prices, commercial caps and billing remain in `wyrd-enterprise`.
Current Gateway metrics and Snowflake-style Query Profile follow-up:
[research and proposal](gateway-performance-query.md). Complete platform
Performance/private trace recommendation: [platform-performance.md](platform-performance.md).

## Usage: background aggregation

The current replacement proposal is [background ingress accounting](usage.md).
It calculates usage during existing background staging, preserves aggregated
summaries through publication/recovery, and projects hourly-bucketed deltas
through Scribe. It adds no usage work to the incoming append/ACK path and no
per-request usage rows. The earlier per-acceptance usage-fence proposal is
withdrawn. Source research for Gateway, Performance and Query below remains.

## Gateway: reuse calls and attempt spans; separate metadata from content

[CallsTable](../../../../crates/vala/vala-bifrost-redux/src/tables/gateway/calls.rs)
already supplies `bifrost.gateway.calls`: call/request ID, operation, models,
deployment, start/terminal time, outcome/error, attempt count, normalized usage,
cost, currency, pricing versions and attribution. Exact decimal amounts remain
strings. Request/response content has separate payload-read authorization.

[CallCapture](../../../../crates/wyrd/wyrd-server/src/components/gateway/capture.rs)
projects one terminal call row and linked GenAI attempt spans into
`bifrost.traces.spans`. There is no separate Gateway attempts table to reuse in
the inspected built-in table definitions. Accounted attempt/call events feed
capture; they do not imply every accounting event has its own Bifrost table.

Important current limitation: capture is opt-in, and `Disabled` explicitly
publishes nothing. Captured call analytics can be incomplete even when calls
succeed. Maintainer agreement: make non-content terminal accounting metadata always
recorded, keeping payloads and optional detailed attempt evidence separately
controlled. This is a deliberate revision of the capture-policy contract and
documentation, not merely changing a default. Keep it off the request's durable
write wait path and expose losses/freshness; do not describe best-effort capture
as an exact provider-invoice ledger. If invoice-grade token accounting becomes
a requirement, it needs durable custody separately agreed.

The UI queries calls for requests, outcomes, latency, known cost and unpriced
calls, filtered by authorized dimensions. Keep currencies and usage units
separate. Do not sum attempt cost and its encompassing terminal call cost.
Use existing attempt spans for drill-down when recorded. Reuse the gateway's
priced accounting result and effective pricing versions; do not reprice old
calls in SQL using today's catalog. Background genai-prices ingestion extends
the existing pricing/snapshot owner; unsupported conditional prices stay
unpriced. The earlier hourly/last-good/tenant-override direction still applies.

Controls continue through existing deployment, governance, fallback, capture
and credential APIs. Secrets remains the credential owner. Keep live quota and
budget state separate from call-history aggregates:
[GatewayUsage](../../../../crates/wyrd/wyrd-server/src/components/gateway/usage.rs)
admits from memory and synchronizes contributions in the background. Its own
contract documents approximate cross-server quotas, stale-state refusals and
possible loss of unpersisted usage on death. Present those actual semantics;
do not imply Bifrost supplies strict real-time budget enforcement.

Pre-invocation refusals may never reach terminal capture. Add a bounded
non-content refusal event on the same calls path if tenant refusal history is
required, with an explicit outcome/nullable-field contract; never infer exact
tenant refusals from fleet counters. No duplicate Gateway analytics table is
needed for the agreed overview.

## Platform Performance: existing metrics, historical backend, platform API

Yes, Prometheus and tracing already exist.
[MetricsBackend](../../../../crates/wyrd/wyrd-server/src/app/metrics.rs)
installs the recorder and serves `/metrics`. Verification phase/overhead/queue
metrics, Gateway latency/phase telemetry, Bifrost operation/profile counters,
resource ledgers and storage operation telemetry provide reusable inputs.
The runtime's managed-byte accounting is not process RSS or host memory.
The resource-plan gauge is configured capacity; the reaped-child CPU reading
is refreshed by benchmark snapshots, not a production CPU sampler.

Recommendation: Prometheus-compatible storage scrapes all replicas. Wyrd's
platform-authenticated server API makes bounded instant/range queries using
configured backend credentials. Requests select a known panel, time range,
resolution and allowed replica/role filters; the server owns PromQL. Bound
series count, response size, deadlines and concurrency. Briefly cache common
range results, cancel stale requests, return units/freshness and distinguish
unconfigured, unavailable, no samples and zero. The browser receives no backend
credentials or arbitrary PromQL proxy. Public machine clients use the same
server contract as the UI.

The inspected server configuration has trace export but no demonstrated
production historical-metrics query integration. Add its deployment-level
configuration and a documented scraper setup as part of delivery. Existing
tenant `bifrost.metrics.points`/`series` store OTLP metric data; their presence
does not mean Wyrd's own Prometheus recorder is ingested there. Reusing them
for fleet telemetry would require collection, histogram/rate/reset semantics
and a platform-owned read boundary. It is more work than the existing
Prometheus ecosystem for this dashboard, so do not build that second path now.

For actual CPU/RSS, select existing deployment exporters where available;
self-hosted installations needing these panels need an explicit supported
collector. If adding a portable in-process sampler, reuse installed process
telemetry facilities and collect asynchronously. Do not repurpose configured
capacity or managed allocation as observed resident memory. Inventory each
approved panel against a real emitted series; add narrowly missing metrics,
including refusal populations, rather than relabeling a nearby counter.

Wyrd already has tenant OTLP collection and configurable operator export.
The requested self-collection flow is native platform trace browsing inside
Wyrd, not an external-viewer-only handoff. The current reserved platform owner
is audit-only and tenant collector authentication does not grant platform read
access. See the [verified boundary and proposed internal operator sink](platform-performance.md).
This is an explicit platform telemetry owner/read capability; it does not
relax isolation between platform identities and customer evidence.

The [Prometheus HTTP API](https://prometheus.io/docs/prometheus/latest/querying/api/)
already defines instant/range queries with range, step, timeout and series
limits; Wyrd's new API should bound and authorize that capability.

## Query: executed operator graph and per-node profile

The maintainer supplied a Snowflake Query Profile screenshot as the target.
A text Explain page is insufficient. Implement an operator graph, row-flow
edges, node metrics, expensive-node ranking, overview, scan/spill statistics
and evidence-backed insights from the actual execution, without rerunning SQL
when the user opens Profile. See the [connected proposal and source gaps](gateway-performance-query.md#4-query-profile-actual-execution-graph).

Oracle already supports Explain/Analyze and distributed metric folding, but
its current QueryProfile flattens same-name operators into counters/debug
output. Preserve per-node/stage identity and introduce a bounded typed profile
contract plus asynchronous retention for opted-in query history. Explain is
the estimated plan; the completed run supplies actual measurements. Neither
Prometheus aggregates nor parsed display strings can reconstruct that graph.

## Decisions and verification

Agreed: background usage aggregation and bookkeeping exclusion; always-recorded
Gateway metadata independent of payload capture; platform Performance metrics
approach. Required Query target: Snowflake-style executed graph. Required trace
journey: native platform browsing when Wyrd collects its own server telemetry.
The follow-up document records the remaining owner/contract decisions and
implementation proposal; no production changes are authorized by these notes.

Observable scenarios for the eventual implementation:

- Ingest returns, process dies before projection, recovery still counts once;
  an acknowledgement lost before checkpoint and cross-node retries count once.
  Publication/compaction/replay do not increase usage. Meter events do not recurse.
  Equivalent transport encodings/batch slices meet the documented byte rule.
- Object completion/retry/reconciliation counts the accepted object once;
  failed multipart completion and staging PUTs do not. New intake counts even
  with identical content. Cross-tenant meter reads are denied.
- Gateway metadata appears with payload capture disabled; sensitive payload
  reads remain denied without their permission. Unknown prices remain unknown,
  currencies remain separate, and the UI discloses recording gaps.
- Platform credentials can fetch fleet series; tenant credentials cannot.
  Replica restart, counter reset, stale data and backend outage render correctly.
  Configured capacity and managed memory never masquerade as observed RSS.
- Plan does not execute the SELECT data root; Analyze does and can be cancelled.
  Both preserve typed parameters, tenant/card/payload restrictions and locator
  redaction. Structured plans and error paths leak no storage credentials.

No production code, migrations, benchmarks or runtime checks were run for this
research. All existing change packets and mock work are preserved.
