# TASK-006 domain review

Subject: base `6f13dfc33`, candidate `d5bb1b09e8b74f15b00c51a439487c638a3e88ea`, approved `spec.md` revision 4. Inspected the cumulative two-commit diff and current affected owners. The candidate remained unchanged.

Scope: diagnostic privacy at collection, private peer ingress and storage; platform authentication, live authorization and audit; SYSTEM_OWNER read/write authority; safe response projection; trace pagination across producer/consumer seams. Collector lifecycle, general bounds and hot-path waits are covered by the system report; UI, mock parity and metrics semantics by the behavior report.

Authority read: root and SQL AGENTS.md; revised review skill, TESTING.md, implementation-execution.md and spec-driven-development.md from the maintainer-specified worktree; maintainer-style.md; approved requirements REQ-021 through REQ-024; implementation-plan.md Orchestrator decisions and Maintainer hard rules; design/platform-performance.md privacy and feedback sections; wyrd-security-posture.md Platform telemetry; bifrost-design.md Platform audit sentinel. Reviewed behavior and proof rather than historical TDD order. Applied conventional UI proportionality.

## Boundary coverage

- Local production path: operator-sampled served work reaches `DiagnosticExport::on_start/on_end`, `diagnostic_copy`, `ServerSpanSink::stage_diagnostic`, `DiagnosticWriter::stage`, and existing `ScribeWrite::ServerSpans`. Projection constructs a new span from exact registered operations, keeps only permitted HTTP/status/error fields, drops trace state/events/links/raw status text, replaces instrumentation scope, and stamps the actual server resource at the writer. Tenant OTLP payloads cannot directly select this path. `OperatorExport` and existing `ServerSampler` preserve operator sampling independence from caller flags. The production local projection is structurally closed.
- Proof inspected: `diagnostics.rs` projection and eligibility unit assertions, `platform_telemetry.rs::tenant_work_reads_back_as_a_safe_platform_trace` real SDK/server/platform journey and durable WAL inspection, and the peer admission unit. The journey injects SQL/table/path/query/header values and checks both stored system rows and platform DTOs. This credibly establishes local projection; it does not establish all canonical peer-envelope fields are refused, as DOM-1 explains.
- Platform HTTP handlers use `PlatformCaller` and call `authorized` before metrics-cache or diagnostic reads. The extractor confirms platform sessions and resolves the current grant on every request, including browser sessions, and rejects tenant credentials. `authorize_read` stages the existing platform decision and commits/releases its transaction before backend IO. The public metrics journey explicitly withdraws permission after a cached answer and observes denial; it verifies one metrics decision for a batched view. Existing generic authorization owns allow/deny audit staging, independent of sink success.
- `platform_administrator_grant` adds only the new platform read permission. Migration `20261125006000_platform_telemetry_grant.sql` reconciles holders of the previous complete fixed administrator set and leaves narrower grants unchanged. This is within REQ-023's approved built-in provisioning change.
- Trace reads fix SYSTEM_OWNER and `bifrost.traces.spans`, acquire the existing tokenless `SystemReadAuthority` with a single table UID grant, and execute through `ScheduledQueryCaller` and Oracle. `oracle_context` rejects token callers selecting SYSTEM_OWNER. Catalog bindings admit only the audit and diagnostic spans tables for writes, and only diagnostic spans for logical reads; follower assignments retain exact authenticated binding and tenant comparisons. No public owner/table/SQL/PromQL selector or tenant-evidence fallback was introduced.
- Each trace search performs one fixed parameterized Oracle statement, with both time bounds; detail performs one statement with trace ID and seven-day lower bound. Tenant isolation is enforced by the SYSTEM_OWNER authority and physical binding, not a caller selector. Responses are reconstructed into safe DTOs and revalidated against `DiagnosticPolicy`. Unknown/expired first-page IDs share not-found behavior. `detail` reports page-local missing ancestry instead of fetching tenant spans. Search pagination has the separate DOM-2 defect.
- Trusted internal Oracle read work is instrumented with `diagnostic_work`. The current journey intentionally permits outer HTTP request edges while asserting internal `bifrost.*` rows do not increase. The system report assesses that origin/exclusion boundary; this report does not duplicate it.

## Proposed findings

### DOM-1 — INCORRECT: private peer validation does not validate the complete closed record

Authority: REQ-021 requires private peer delivery to validate the same safe schema; REQ-022 forbids arbitrary nested metadata and customer content before storage. The privacy design explicitly requires an empty fixed scope, no arbitrary resource fields, a 4 KiB record ceiling, and revalidation of the closed schema at private peer ingress. Architecture requires each peer-submitted system-owner frame to pass the same closed policy.

Location: `crates/wyrd/wyrd-server/src/components/platform/telemetry/traces.rs:428-452` (`admits_diagnostic_frame`) and `:462-520` (`decode`); invoked at `grpc/capture_peer.rs:75-89` before `ScribeBatch::into_frame` and `ingest_frame`.

Starting state and trigger: a private authenticated peer submits a valid canonical diagnostic frame derived from the normal projection, with an otherwise valid row but recognizable customer content added to the instrumentation scope's attributes, name, version or schema URL, or to the resource schema URL/entity references. A concrete minimal example is the existing `diagnostic_frame` fixture with `InstrumentationScope.attributes` containing `customer.secret = "zqtenantsecret7319"`.

Expected: ingress refuses that whole unsafe system-owner diagnostic frame before Scribe stores it. The accepted record must obey the same complete projection and record ceiling as local diagnostics.

Actual/source evidence: `decode` validates the registered operation, service identity, span attributes and resource attributes, plus typed IDs/timestamps/role/version/replica. `admits_diagnostic_frame` additionally checks empty trace state, status description, events and links. Neither inspects scope fields or resource schema/entity fields, requires the projection-version attribute to be present, or enforces the per-record size ceiling. `SpansTable` canonically stores `resource_schema_url`, `resource_entity_refs`, `scope_name`, `scope_version`, `scope_attributes` and `scope_schema_url` (`tables/traces/spans.rs:97-114`). Its generic canonical validation and `refuse_forged_span_derivations` (`projection.rs:740-876`) preserve valid scope data and do not apply diagnostic privacy. Thus the example passes this private diagnostic guard and generic canonical storage validation. Large ignored scope metadata likewise bypasses the peer's diagnostic record ceiling; the producer's local check cannot validate a received peer row.

Proof gap in current negative assertion: `system_owner_spans_are_admitted_only_inside_the_projection` rejects only extra span attributes and undecodable empty bytes. It never alters canonical scope/resource envelope fields, removes the required projection marker, or exceeds the diagnostic record bound. This is a source-backed implementation defect at an explicitly required safety boundary, not an allegation that the current local producer emits secrets.

Consequence: the independently specified private ingress guard can persist prohibited customer metadata under the platform owner. Safe read DTO masking does not repair stored privacy.

Smallest correction: complete validation at the existing private diagnostic-policy/ingress owner using the canonical table's existing envelope meaning; require forbidden canonical fields to be empty/default and mandatory projection metadata present, and enforce the per-record ceiling before admission. Preserve normal canonical tenant trace storage and the existing peer/outbox transport. Extend the existing focused peer admission test with canonical safe/unsafe envelope and oversize cases; no new queue, table, framework or protocol is needed.

### DOM-2 — INCORRECT: trace cursor paginates entry spans before trace deduplication

Authority: REQ-024's stable start-time/trace-ID search cursor and TASK-006 S04b's existing stable pagination/no-repeat trace-search outcome. REQ-023 defines these responses as server trace summaries, and the supplied journey asserts each trace appears once.

Location: `crates/wyrd/wyrd-server/src/components/platform/telemetry/traces.rs:159-164,227-274`.

Starting state and trigger: a normally instrumented external client sends two sequential Wyrd HTTP requests in the same distributed trace, with the same trace ID and distinct parent span IDs. Both stored `request` spans are remote entry spans, at different start times. Other traces may also be present. Read the platform trace search with `limit: 1`, then follow `next_cursor` over a fixed window.

Expected: each trace summary has one stable position; the next page advances to another trace instead of displaying the trace just read.

Actual/source evidence: SQL selects every entry span, orders those spans by their own start time and trace ID, and applies `LIMIT limit+1`. Only afterward does `HashSet<trace_id>` deduplicate the current page. Page one returns the later entry of trace T and its start-time/T cursor. Page two's `start < cursor.start` predicate admits T's earlier entry, and the fresh page-local set returns T again. With larger pages, entry rows consume LIMIT slots before trace deduplication and may underfill a page. Exact retry duplicates with the same timestamp/ID are not this example; this is supported distributed tracing with multiple genuine server entries in one trace.

Proof limitation: the existing journey creates distinct test trace IDs and compares a normal page against two one-item pages. Its within-page set assertion does not exercise multiple entry spans sharing one trace ID across pages.

Consequence: platform callers following a stable cursor can receive the same trace repeatedly and consume page slots without progressing through the trace population.

Smallest correction: select one deterministic summary/ordering position per trace inside the existing server-owned query before applying cursor and LIMIT, keeping tenant/time pruning and one query per search. Test a real client trace containing multiple Wyrd requests, another trace, and small-page traversal over a fixed window. Do not add durable deduplication state or coordination. The behavior report independently covers subsystem filtering; this finding is limited to pagination and identity.

## Verification and limits

No production or test source changed. CodeGraph was consulted before source tracing; narrow source reads supplied ranges and files its result did not cover. Inspected test assertions and supplied task evidence C3/C4/C9, with the recorded production-equivalent revision relationship supplied by the orchestrator. Candidate lint log ends `exit 0`. No new Cargo process was started, honoring shared-target serialization. The orchestrator's local mise trust failure is an environment limit; no setup failure is classified as a product finding. This report proposes DOM-1 and DOM-2 for fresh independent validation and does not issue the task verdict.
