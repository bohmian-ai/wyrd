# Gateway, platform traces and Query Profile

Current handoff, 2026-11-25: the maintainer-agreed
[decision record](decision-recommendations.md) and
[merged-main reconciliation](notes.md#merged-main-reconciliation--2026-11-25)
govern this research. PR #244 is integrated. Earlier awaiting-agreement or
pending-integration language below is historical, not an open decision or scope
exclusion. The finalized design is ready for spec; no spec approval or production
implementation is implied.


Source research: 2026-11-25, OSS HEAD `b80c67cb6`. No production edits,
configuration changes or runtime tests. Recommendations are distinct from
maintainer decisions. Revalidate affected owners after integrating PR 244.

## Decisions from this discussion

- Agreed: always record Gateway non-content usage/cost metadata independently
  of payload capture, reusing `bifrost.gateway.calls`.
- Agreed: platform Performance metrics approach from backend.md, including
  bounded server-side Prometheus queries, real CPU/RSS sources and honest units.
- Requirement: platform admins should inspect wyrd-server traces inside Wyrd
  when Wyrd collects its own telemetry. An external trace viewer is not the
  desired primary flow for self-collection.
- Maintainer clarification: the platform journey is fleet performance plus
  wyrd-server-specific diagnostic traces while preserving tenant privacy.
  Platform trace access is not access to tenant payloads or tenant Observe.
- Requirement: Query Profile resembles the supplied Snowflake screenshot:
  visual operator graph, rows between operators, node costs, expensive nodes,
  profile overview, statistics and evidence-backed insights. A text Explain
  viewer alone does not meet this requirement.

## 2. Gateway metrics and LiteLLM research

Maintainer agreement, 2026-11-25: the Wyrd recommendations in this section
are agreed. Reuse gateway.calls, extend mandatory non-content metadata with
bounded per-call timings and compact attempt summaries, record authenticated
policy refusals, preserve provider-supported usage detail and unknown pricing,
and expose recording health. Keep caller/model/deployment analytics in
authorized Bifrost queries and closed fleet metrics in Prometheus. LiteLLM's
other features are comparison evidence, not an agreement to implement every
feature in its catalog. Exact typed fields remain to be specified from these
agreed meanings; no production implementation or spec approval is implied.

[LiteLLM's published catalog](https://docs.litellm.ai/docs/proxy/prometheus)
includes proxy/deployment traffic and failures; spend and token subtypes;
end-to-end/provider/first-token latency and overhead; response-cache versus
provider prompt-cache metrics; deployment cooldown/fallbacks; rate limits and
budgets; guardrail/MCP/batch activity; and logging/queue/dependency health.
It also supports caller labels and discusses limiting their cardinality.
These are comparison inputs, not a requirement to copy LiteLLM's features or
labels into Wyrd.

Proposed Wyrd coverage, based on our existing owners:

| User question | Existing input | Required extension / treatment |
|---|---|---|
| How much traffic succeeds, fails, cancels or times out? | Call outcome, timestamps and fleet counters | Mandatory metadata irrespective of payload policy; add tenant-attributable policy refusals with stable reasons. Unauthenticated traffic remains fleet-level. |
| What did it consume and cost? | Normalized usage, exact cost/currency and pricing versions | Preserve provider-supported detail and unpriced/unknown populations; map provider, model, deployment and authorized attribution. Never reprice history. |
| Is delay in Wyrd or the provider? | Gateway phase/wait/overhead/upstream histograms | Persist bounded non-content per-call timing summary for tenant filters. Preserve arrival-to-terminal versus admitted-to-terminal definitions. |
| How quickly did streaming output start and continue? | Current call row has start/end only | Record first actual content/token timing, not headers or empty stream chunks. Add generation duration and output-token counts where available; mark unsupported/missing measurements unknown. |
| Are retries/fallbacks hiding provider failures? | Attempt count and linked attempt spans | Retain bounded structured attempt summaries in the call record so overview/fallback statistics do not require full tracing; include deployment/provider, outcome, duration, error and retry/fallback classification. Do not add call and attempt costs together. |
| Is caching changing usage or cost? | Provider-native and normalized usage | Expose reported cache-read/cache-creation/reasoning/audio quantities correctly. These may be subsets or distinct charge dimensions; do not blindly add them to totals. A gateway response cache is a separate capability, not implied by provider caching. |
| Which constraints are affecting calls? | Governance policy and GatewayUsage state | Show configured/remaining quota and budget, reset time and refusal reason; preserve approximate cross-replica semantics. Provider rate-limit headroom needs adapter/header support, not inference from tenant quota. |
| Are deployments recovering? | Replica-local DeploymentHealth | Expose measured attempt failures/fallback recovery and replica-local cooldown state as such, rather than a fabricated global health status. |
| Is accounting itself healthy? | Outbox loss/backlog and pricing state | Show metadata recording failures, missing usage/pricing and freshness. No provider invoice reconciliation ratio without a real provider-bill input. |

The call table is the tenant analytical source; extend its typed payload/schema
for timings, compact attempts and refusal semantics. Existing attempt spans
remain a drill-down, not the sole source for mandatory call facts. Build these
facts from the runtime's existing execution/accounting result, not by reparsing
payload content or making another provider call. Keep exact decimals and
currencies separate. Error groups are stable Wyrd codes/provider categories,
not unbounded raw exception messages.

The current call row records operation, requested/resolved model, deployment,
streaming, started/terminal timestamps, outcome/error, attempt count, normalized
usage, cost, currency and pricing versions. It does not currently persist
TTFT, a full phase breakdown or a structured attempts list. Existing attempt
spans have individual timings, deployment/model and usage/cost. See
`wyrd-spec/src/gateway/record.rs` and `tables/gateway/calls.rs`.

Fleet Prometheus keeps closed, low-cardinality labels per architecture. Tenant,
principal, credential, workload and model/deployment exploration belongs in
authorized Bifrost queries or bounded control APIs; do not copy LiteLLM's
email/key/IP labels into our public metrics. Token-dimension translation must
cover each provider adapter; an open `dimension` field is not proof every
adapter already supplies all token subtypes.

Mandatory metadata must survive disabled/failed/oversized payload capture as
an independent bounded write. Stage through the existing outbox without adding
a synchronous persistence wait or payload-slot reservation merely to record a
metadata-only call. Under saturation, expose loss rather than changing a call's
success into failure. Payload capture retains its existing separate controls.
This is always-attempted analytical recording, not a promise of crash-proof
provider-invoice accounting.

## 3. Platform Performance and private server traces

The complete current recommendation is [platform-performance.md](platform-performance.md).
It explicitly separates verified existing capabilities, reuse, extensions and
new work. It supersedes the earlier platform section here: reuse Wyrd's
instrumentation, sampling, Scribe, canonical span storage, platform auth and
trace rendering; extend the safe projection, reserved-owner binding and private
writer; add bounded platform reads and historical metric/UI connections.
The document states configuration, privacy fields, permission/API contracts,
retention, sampling, bounds, overload behavior and proof. It remains proposed,
not an approved spec or evidence of deployed self-collection.

## 4. Query Profile: actual execution graph

The screenshot is the target interaction. The user runs SQL, sees results,
opens Profile, locates the most expensive operator, clicks it and inspects
its input/output, expressions, timings, scan/pruning and spill evidence.
Opening the profile does not re-execute the SQL.

[Snowflake's reference](https://docs.snowflake.com/en/user-guide/ui-snowsight-activity)
describes the operator graph and the overview, expensive-node, statistics,
attributes and insight panes. This supplies the UI pattern, not metric
semantics to copy blindly.

Implement these connected pieces:

1. Extend the Bifrost request with an explicit profile option. Query UI requests
   a profile for its run; ordinary SDK/internal queries need not produce stored
   plan documents. The selected physical plan receives per-query node/stage
   identities; repeated Filter/Aggregate operators remain distinct.
2. Execute that same plan and stream ordinary results. Use existing DataFusion
   metrics plus Oracle queue/planning/admission timings. Snapshot per-node
   metrics at terminal before releasing plan resources; keep a compact bounded
   document, never retain the plan or Arrow buffers for history.
3. Reuse `oracle/exec.rs::record_distributed_scan_metrics`, which already calls
   the pinned distributed metric rewrite and returns a metric-carrying plan.
   Preserve its stage/node structure instead of flattening by operator name.
   Record incomplete metrics explicitly on timeout/cancellation/worker loss;
   do not wait past the existing query deadline for a perfect profile.
4. Define a versioned structured `QueryExecutionProfile` in wyrd-spec: request
   ID/status/class, timing summary, nodes/edges/stages, typed metrics with units,
   estimated-versus-actual markers, coverage and truncation. Snapshot directly
   from the executed plan; the frontend never parses EXPLAIN display strings.
5. Return bounded profile information through the existing query protocol and
   persist opted-in documents asynchronously through Scribe for query-history
   access by request ID. A proposed `bifrost.system.query_profiles` managed
   table stores one document per profiled execution, with bounded retention.
   Profile loss must not change query success. Apply original query table/Card/
   payload scopes to profile access, including after permission revocation;
   redact locators, credentials, bind values and expression literals.
6. Render the operator graph with pan/zoom/fit and selected-node detail. Edges
   show measured row flow where available; stages/shuffles are explicit. The
   sidebar ranks expensive nodes and shows summary/scan/spill statistics.
   Initial insights are deterministic observations backed by recorded metrics,
   such as spill or poor pruning. A full scan is not automatically a defect.

Existing `QueryProfile` is insufficient by itself: `fold_plan` combines every
node with the same operator name, keeps only additive metrics, and emits fleet
counters/debug events. The query terminal currently has class/outcome/rows/
warnings/source completion, not a graph document. These are concrete backend
extensions, not merely rendering the current response differently.

Initial node metrics: elapsed compute, input/output rows and batches, scanned
bytes, relevant file/row-group pruning, spill counts/bytes and available memory
measurements. Add query-scoped cache-read and I/O observations where the approved
profile requires them; do not substitute global counters or configured memory.
Missing metrics are absent with coverage information, never fabricated zero.

The overview separates elapsed wall time from accumulated operator compute;
parallel compute can exceed wall time. Rank nodes by measured accumulated
compute initially and label percentages as share of summed reported operator
compute. Do not present that as a wall-time decomposition or assume all
operator timers are mutually exclusive. Use actual phase intervals for any
wall-time breakdown. Network, memory, files and rows retain explicit units and
aggregation rules.

Plain Explain remains a pre-execution estimated plan. Analyze remains an
explicit diagnostic execution. Neither is a hidden second execution needed to
populate the completed run's profile. The pinned
[DataFusion 55.1 documentation](https://datafusion.apache.org/versions/55.1.0/user-guide/explain-usage.html)
confirms operator metrics/structured Explain facilities; our typed execution
document still needs Wyrd authorization, redaction and bounded serialization.

## Observable verification

- Metadata appears with payload recording disabled or rejected; caller/model
  filters preserve timing and cost semantics, and unsupported token detail
  stays unknown. Provider failures followed by success remain visible without
  inflating the logical request count. Saturated recording does not stall calls.
- With only Wyrd self-collection enabled, a real wyrd-server request yields a
  trace accessible through the platform console/API. A tenant cannot write or
  read the platform stream; a platform credential cannot read arbitrary tenant
  traces. Disabling self-collection does not break tenant Observe. Export/read
  traffic does not recursively create telemetry.
- Query executes once, returns results and exposes its actual graph. Two same-
  type operators have separate nodes; distributed metrics map to their stages.
  Cancellation, partial results and metric-fold failure remain inspectable and
  correctly incomplete. Profile persistence is asynchronous, bounded and
  separately reports loss; a profile document releases execution memory.
- Reopening a saved profile does not execute SQL. Current query scopes govern
  access; profile expressions and paths reveal no forbidden payload or secrets.

The [platform recommendation](platform-performance.md) now specifies its owner,
authorization and configuration choices for maintainer agreement. Remaining
Gateway/Query decisions: precise per-call metric fields; profile retention/size
limits and retrieval permission contract. The user-facing
scope is settled; these decisions must be designed, not used to defer a page.
